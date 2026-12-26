//! TIDAL music provider: device login, search, playlists,
//! favorites, likes, cover art and stream resolution.
//!
//! The provider wraps the `tidalrs` client. Construction reads
//! the saved session file and makes no network call. The first
//! login, catalog or play call reaches the network. Nothing runs
//! while the provider is unused.
//!
//! TIDAL tracks carry no stream source. Stream URLs expire, so
//! the provider resolves a fresh URL at play time through the
//! `SourceResolver` trait. Queue state and local playlists never
//! hold a signed URL.

use async_trait::async_trait;
use base64::Engine;
use common_structs::{
    MediaKind, ProviderId, TrackKey, TrackMetadata, TrackSource, format_duration_secs,
};
use download_manager::{DownloadError, TrackDownloader};
use recvrd_api::{
    AuthState, AuthStatus, MusicApi, Playlist, PlaylistDetail, PlaylistEditError, SearchResults,
    TidalLoginState, TidalLoginStatus, Track, TrackDetail,
};
use recvrd_core::{CoverFetcher, SourceResolver, TidalConfig, TidalQuality, Track as CoreTrack};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tidalrs::{
    Album, AudioQuality, Authz, Error as TidalError, List, Playlist as TidalPlaylist, ResourceType,
    SearchQuery, TidalClient, Track as TidalTrack,
};

/// Largest cover image the fetcher accepts.
const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;
/// Smallest cover image the fetcher accepts.
const MIN_COVER_BYTES: usize = 1024;
/// Items per catalog page.
const PAGE_SIZE: u32 = 100;
/// Most items one list call returns. The cap stops a runaway
/// page loop on a very large library.
const MAX_ITEMS: usize = 5000;
/// The playlist ID of the favorite tracks list.
const FAVORITES_ID: &str = "favorites";
/// The playlist ID prefix of an album. An album plays as a
/// playlist, in album order.
const ALBUM_PREFIX: &str = "album:";
/// Error text for a call without a user session.
const LOGIN_REQUIRED: &str = "TIDAL login is required. Log in from the web UI.";
/// Error text for a call while offline mode is on.
const OFFLINE: &str = "offline mode is on";
/// Error text for a playlist edit. TIDAL playlists are read-only.
const READ_ONLY: &str = "TIDAL playlists are read-only in recvrd";
/// Largest saved session file the provider reads.
const MAX_SESSION_BYTES: u64 = 64 * 1024;
/// Largest manifest body the provider decodes.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
/// Largest provider error text the daemon returns to a client.
const MAX_ERROR_CHARS: usize = 200;
/// Longest device login window the provider accepts.
const MAX_LOGIN_SECONDS: u64 = 3600;
/// TIDAL API request timeout.
const TIDAL_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// TIDAL connection timeout.
const TIDAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A device login that waits for the user.
struct PendingLogin {
    url: String,
    user_code: String,
    expires_at: Instant,
}

/// Shared provider state. The login task and the provider hold
/// the same state.
struct State {
    client: RwLock<Arc<TidalClient>>,
    pending: Mutex<Option<PendingLogin>>,
    last_error: Mutex<Option<String>>,
    generation: Mutex<u64>,
    session_lock: Mutex<()>,
    login_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    offline: AtomicBool,
    /// Client generation. A token refresh from an old client must
    /// not save its session over the current one.
    epoch: AtomicU64,
    /// True after logout or session invalidation. A late token
    /// refresh from an old client must not restore the session file.
    revoked: AtomicBool,
}

fn build_http_client(
    timeout: Duration,
    connect_timeout: Duration,
) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(connect_timeout)
        .build()
        .map_err(|error| format!("could not build the TIDAL HTTP client: {error}"))
}

/// The TIDAL provider.
pub struct TidalProvider {
    client_id: String,
    client_secret: String,
    quality: TidalQuality,
    session_path: PathBuf,
    api_base_url: Option<String>,
    auth_base_url: Option<String>,
    http: reqwest::Client,
    state: Arc<State>,
}

impl TidalProvider {
    /// Create a provider from its configuration. The session file
    /// holds the saved user session. Construction makes no
    /// network call.
    pub fn new(config: &TidalConfig, session_path: PathBuf) -> Result<Self, String> {
        if !config.is_configured() {
            return Err("tidal.client_id and tidal.client_secret must both be set".to_string());
        }
        let client_id = config.client_id.clone().unwrap_or_default();
        let client_secret = config.client_secret.clone().unwrap_or_default();
        let http = build_http_client(TIDAL_HTTP_TIMEOUT, TIDAL_CONNECT_TIMEOUT)?;
        let provider = Self {
            client_id: client_id.trim().to_string(),
            client_secret: client_secret.trim().to_string(),
            quality: config.quality,
            session_path,
            api_base_url: None,
            auth_base_url: None,
            http,
            state: Arc::new(State {
                client: RwLock::new(Arc::new(TidalClient::new(String::new()))),
                pending: Mutex::new(None),
                last_error: Mutex::new(None),
                generation: Mutex::new(0),
                session_lock: Mutex::new(()),
                login_task: Mutex::new(None),
                offline: AtomicBool::new(false),
                epoch: AtomicU64::new(0),
                revoked: AtomicBool::new(false),
            }),
        };
        let session = load_session(&provider.session_path);
        let client = provider.build_client(session);
        *provider.state.client.write().unwrap() = Arc::new(client);
        Ok(provider)
    }

    /// Point the provider at other API and auth base URLs. Tests
    /// use this method with a local mock. The saved session
    /// stays in place.
    pub fn with_base_urls(mut self, api_base_url: String, auth_base_url: String) -> Self {
        self.api_base_url = Some(api_base_url);
        self.auth_base_url = Some(auth_base_url);
        let session = self.client().get_authz().map(|authz| (*authz).clone());
        let client = self.build_client(session);
        *self.state.client.write().unwrap() = Arc::new(client);
        self
    }

    /// Build a TIDAL client. A refresh saves the new session to
    /// the session file. The callback never saves an application
    /// token, because it has no user.
    fn build_client(&self, session: Option<Authz>) -> TidalClient {
        let session_path = self.session_path.clone();
        let state = self.state.clone();
        let epoch = state.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let mut client = TidalClient::new(self.client_id.clone())
            .with_client(self.http.clone())
            .with_client_secret(self.client_secret.clone())
            .with_authz_refresh_callback(move |authz| {
                if authz.user_id.is_some() {
                    let _guard = state.session_lock.lock().unwrap();
                    if state.epoch.load(Ordering::SeqCst) == epoch
                        && !state.revoked.load(Ordering::SeqCst)
                        && let Err(error) = save_session(&session_path, &authz)
                    {
                        log::warn!("could not save the TIDAL session: {error}");
                    }
                }
            });
        if let Some(url) = &self.api_base_url {
            client = client.with_api_base_url(url.clone());
        }
        if let Some(url) = &self.auth_base_url {
            client = client.with_auth_base_url(url.clone());
        }
        if let Some(session) = session {
            if let Some(country) = &session.country_code {
                client = client.with_country_code(country.clone());
            }
            client = client.with_authz(session);
        }
        client
    }

    fn client(&self) -> Arc<TidalClient> {
        self.state.client.read().unwrap().clone()
    }

    fn logged_in(&self) -> bool {
        self.client().get_user_id().is_some()
    }

    fn check_online(&self) -> Result<(), String> {
        if self.state.offline.load(Ordering::SeqCst) {
            Err(OFFLINE.to_string())
        } else {
            Ok(())
        }
    }

    /// Return the client for a catalog call. The call needs
    /// online mode and a user session.
    fn ready_client(&self) -> Result<Arc<TidalClient>, String> {
        self.check_online()?;
        let client = self.client();
        if client.get_user_id().is_none() {
            return Err(LOGIN_REQUIRED.to_string());
        }
        Ok(client)
    }

    /// Start a device login. The daemon polls TIDAL in the
    /// background. The returned status carries the verification
    /// link and the user code.
    pub async fn start_login(&self) -> Result<TidalLoginStatus, String> {
        self.check_online()?;
        if self.logged_in() {
            return Ok(self.login_status());
        }
        let generation = self.begin_login_attempt();
        let client = Arc::new(self.build_client(None));
        *self.state.client.write().unwrap() = client.clone();
        let device = match client.device_authorization().await {
            Ok(device) => device,
            Err(error) => {
                let message = map_error(&error);
                if self.is_current_generation(generation) {
                    *self.state.last_error.lock().unwrap() = Some(message.clone());
                }
                return Err(message);
            }
        };
        if !self.is_current_generation(generation) {
            return Ok(self.login_status());
        }
        self.check_online()?;
        if self.logged_in() {
            return Ok(self.login_status());
        }
        let Some(url) = safe_tidal_url(&device.url) else {
            let message = "TIDAL sent an invalid login link.".to_string();
            *self.state.last_error.lock().unwrap() = Some(message.clone());
            return Err(message);
        };
        let expires_in = device.expires_in.min(MAX_LOGIN_SECONDS);
        *self.state.last_error.lock().unwrap() = None;
        *self.state.pending.lock().unwrap() = Some(PendingLogin {
            url,
            user_code: device.user_code.clone(),
            expires_at: Instant::now() + Duration::from_secs(expires_in),
        });
        let state = self.state.clone();
        let session_path = self.session_path.clone();
        let device_code = device.device_code;
        let interval = device.interval;
        let handle = tokio::spawn(async move {
            let result = client
                .wait_for_authorization(&device_code, expires_in, interval)
                .await;
            let _guard = state.session_lock.lock().unwrap();
            // A logout, an offline switch or a newer login owns the
            // state now. The old task must not restore a session.
            if *state.generation.lock().unwrap() != generation {
                return;
            }
            *state.pending.lock().unwrap() = None;
            if state.offline.load(Ordering::SeqCst) || state.revoked.load(Ordering::SeqCst) {
                return;
            }
            match result {
                Ok(token) => {
                    *state.last_error.lock().unwrap() = None;
                    if let Err(error) = save_session(&session_path, &token.authz()) {
                        log::warn!("could not save the TIDAL session: {error}");
                        let message =
                            format!("TIDAL login worked, but the session did not save: {error}");
                        *state.last_error.lock().unwrap() = Some(message);
                        state.revoked.store(true, Ordering::SeqCst);
                        *state.client.write().unwrap() = Arc::new(TidalClient::new(String::new()));
                        let _ = remove_session_files(&session_path);
                    } else {
                        log::info!("TIDAL login complete");
                    }
                }
                Err(error) => {
                    *state.last_error.lock().unwrap() = Some(map_error(&error));
                }
            }
        });
        *self.state.login_task.lock().unwrap() = Some(handle);
        Ok(self.login_status())
    }

    /// Start a fresh login attempt and cancel the previous one.
    fn begin_login_attempt(&self) -> u64 {
        self.state.revoked.store(false, Ordering::SeqCst);
        let generation = self.cancel_pending_login();
        *self.state.last_error.lock().unwrap() = None;
        generation
    }

    /// Cancel a pending login and stop its polling task.
    fn cancel_pending_login(&self) -> u64 {
        let generation = {
            let mut current = self.state.generation.lock().unwrap();
            *current += 1;
            *current
        };
        if let Some(handle) = self.state.login_task.lock().unwrap().take() {
            handle.abort();
        }
        *self.state.pending.lock().unwrap() = None;
        generation
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        *self.state.generation.lock().unwrap() == generation
    }

    /// Drop the user session and the saved tokens.
    fn invalidate_session(&self, message: String) {
        self.state.revoked.store(true, Ordering::SeqCst);
        self.cancel_pending_login();
        let _guard = self.state.session_lock.lock().unwrap();
        *self.state.last_error.lock().unwrap() = Some(message);
        let client = self.build_client(None);
        *self.state.client.write().unwrap() = Arc::new(client);
        if let Err(error) = remove_session_files(&self.session_path) {
            log::warn!("{error}");
        }
    }

    /// Report the login state. A pending login carries the
    /// verification link, the user code and the seconds left.
    pub fn login_status(&self) -> TidalLoginStatus {
        if self.logged_in() {
            return TidalLoginStatus {
                state: TidalLoginState::LoggedIn,
                ..Default::default()
            };
        }
        if let Some(pending) = self.state.pending.lock().unwrap().as_ref() {
            let left = pending
                .expires_at
                .saturating_duration_since(Instant::now())
                .as_secs();
            return TidalLoginStatus {
                state: TidalLoginState::Pending,
                verification_url: Some(pending.url.clone()),
                user_code: Some(pending.user_code.clone()),
                expires_in_secs: Some(left),
                message: None,
            };
        }
        if let Some(error) = self.state.last_error.lock().unwrap().clone() {
            return TidalLoginStatus {
                state: TidalLoginState::Error,
                message: Some(error),
                ..Default::default()
            };
        }
        TidalLoginStatus {
            state: TidalLoginState::LoggedOut,
            message: Some(LOGIN_REQUIRED.to_string()),
            ..Default::default()
        }
    }

    /// Log out. The provider drops the session, deletes the
    /// session file and cancels a pending login.
    pub fn logout(&self) -> TidalLoginStatus {
        self.state.revoked.store(true, Ordering::SeqCst);
        self.cancel_pending_login();
        let _guard = self.state.session_lock.lock().unwrap();
        *self.state.last_error.lock().unwrap() = None;
        let client = self.build_client(None);
        *self.state.client.write().unwrap() = Arc::new(client);
        if let Err(error) = remove_session_files(&self.session_path) {
            *self.state.last_error.lock().unwrap() = Some(error);
        }
        drop(_guard);
        self.login_status()
    }

    fn provider_error(&self, error: &TidalError) -> String {
        let message = map_error(error);
        if is_auth_failure(error) {
            self.invalidate_session(message.clone());
        }
        message
    }

    /// Read every page of a list call. The cap stops the loop.
    async fn read_pages<T, F, Fut>(&self, mut fetch: F) -> Result<Vec<T>, String>
    where
        F: FnMut(u32, u32) -> Fut,
        Fut: std::future::Future<Output = Result<List<T>, TidalError>>,
    {
        let mut items = Vec::new();
        loop {
            let page = fetch(items.len() as u32, PAGE_SIZE)
                .await
                .map_err(|error| self.provider_error(&error))?;
            let total = page.total;
            let count = page.items.len();
            items.extend(page.items);
            if count == 0 || items.len() >= total || items.len() >= MAX_ITEMS {
                break;
            }
        }
        items.truncate(MAX_ITEMS);
        Ok(items)
    }

    async fn favorite_tracks(&self) -> Result<Vec<Track>, String> {
        let client = self.ready_client()?;
        let favorites = self
            .read_pages(|offset, limit| {
                let client = client.clone();
                async move {
                    client
                        .favorite_tracks(Some(offset), Some(limit), None, None)
                        .await
                }
            })
            .await?;
        Ok(favorites
            .iter()
            .map(|favorite| track_from_tidal(&favorite.item, Some(true)))
            .collect())
    }

    async fn album_detail(&self, album_id: u64) -> Result<PlaylistDetail, String> {
        let client = self.ready_client()?;
        let album = client
            .album(album_id)
            .await
            .map_err(|error| self.provider_error(&error))?;
        let tracks = self
            .read_pages(|offset, limit| {
                let client = client.clone();
                async move {
                    client
                        .album_tracks(album_id, Some(offset), Some(limit))
                        .await
                }
            })
            .await?;
        Ok(PlaylistDetail {
            playlist: playlist_from_album(&album),
            tracks: tracks
                .iter()
                .map(|track| track_from_tidal(track, None))
                .collect(),
        })
    }

    async fn playlist_detail_by_uuid(&self, uuid: &str) -> Result<PlaylistDetail, String> {
        let client = self.ready_client()?;
        let playlist = client
            .playlist(uuid)
            .await
            .map_err(|error| self.provider_error(&error))?;
        let uuid = uuid.to_string();
        let tracks = self
            .read_pages(|offset, limit| {
                let client = client.clone();
                let uuid = uuid.clone();
                async move {
                    client
                        .playlist_tracks(&uuid, Some(offset), Some(limit))
                        .await
                }
            })
            .await?;
        Ok(PlaylistDetail {
            playlist: playlist_from_tidal(&playlist),
            tracks: tracks
                .iter()
                .map(|track| track_from_tidal(track, None))
                .collect(),
        })
    }

    /// Resolve the stream source of one track at the configured
    /// quality. A quality the track or the account cannot serve
    /// falls back to the next lower quality.
    async fn resolve_track(&self, track_id: u64) -> Result<TrackSource, String> {
        let client = self.ready_client()?;
        let mut quality = self.quality;
        loop {
            match client
                .track_dash_playback_info(track_id, audio_quality(quality))
                .await
            {
                Ok(info) => {
                    let requested = audio_quality(quality);
                    if info.audio_quality != requested {
                        log::info!(
                            "TIDAL serves {} when {} is requested",
                            info.audio_quality.as_ref(),
                            requested.as_ref()
                        );
                    }
                    match source_from_manifest(&info.manifest_mime_type, &info.manifest) {
                        Ok(source) => return Ok(source),
                        Err(error) => match quality.lower() {
                            // A DASH or encrypted manifest at this
                            // quality can still serve a lower one.
                            Some(lower) if error.fallback => quality = lower,
                            _ => return Err(error.message),
                        },
                    }
                }
                Err(error) => match quality.lower() {
                    Some(lower) if quality_fallback(&error) => quality = lower,
                    _ => return Err(self.provider_error(&error)),
                },
            }
        }
    }
}

impl Drop for TidalProvider {
    fn drop(&mut self) {
        if let Some(handle) = self.state.login_task.lock().unwrap().take() {
            handle.abort();
        }
    }
}

#[async_trait]
impl MusicApi for TidalProvider {
    fn auth_status(&self, provider: ProviderId) -> Option<AuthStatus> {
        if provider != ProviderId::Tidal {
            return None;
        }
        if self.logged_in() {
            return Some(AuthStatus::default());
        }
        if self.state.pending.lock().unwrap().is_some() {
            return Some(AuthStatus {
                state: AuthState::Missing,
                source: None,
                message: Some(
                    "TIDAL login waits for approval. Open the link in the web UI.".to_string(),
                ),
            });
        }
        if let Some(error) = self.state.last_error.lock().unwrap().clone() {
            let expired = error.contains("session expired") || error.contains("login is required");
            return Some(AuthStatus {
                state: if expired {
                    AuthState::Expired
                } else {
                    AuthState::Invalid
                },
                source: None,
                message: Some(error),
            });
        }
        Some(AuthStatus {
            state: AuthState::Missing,
            source: None,
            message: Some(LOGIN_REQUIRED.to_string()),
        })
    }

    async fn playlists(&self, provider: ProviderId) -> Result<Vec<Playlist>, String> {
        check_provider(provider)?;
        let client = self.ready_client()?;
        let favorites = client
            .favorite_tracks(Some(0), Some(1), None, None)
            .await
            .map_err(|error| self.provider_error(&error))?;
        let user_playlists = self
            .read_pages(|offset, limit| {
                let client = client.clone();
                async move { client.user_playlists(Some(offset), Some(limit)).await }
            })
            .await?;
        let mut playlists = vec![Playlist {
            id: FAVORITES_ID.to_string(),
            name: "Favorite tracks".to_string(),
            subtitle: "TIDAL favorites".to_string(),
            item_count: u32::try_from(favorites.total).ok(),
            ..Default::default()
        }];
        playlists.extend(user_playlists.iter().map(playlist_from_tidal));
        Ok(playlists)
    }

    async fn playlist(&self, provider: ProviderId, id: &str) -> Result<Vec<Track>, String> {
        check_provider(provider)?;
        Ok(self.playlist_detail(provider, id).await?.tracks)
    }

    async fn playlist_detail(
        &self,
        provider: ProviderId,
        id: &str,
    ) -> Result<PlaylistDetail, String> {
        check_provider(provider)?;
        if id == FAVORITES_ID {
            let tracks = self.favorite_tracks().await?;
            return Ok(PlaylistDetail {
                playlist: Playlist {
                    id: FAVORITES_ID.to_string(),
                    name: "Favorite tracks".to_string(),
                    subtitle: "TIDAL favorites".to_string(),
                    item_count: u32::try_from(tracks.len()).ok(),
                    ..Default::default()
                },
                tracks,
            });
        }
        if let Some(album_id) = id.strip_prefix(ALBUM_PREFIX) {
            let album_id = parse_track_id(album_id)?;
            return self.album_detail(album_id).await;
        }
        check_playlist_id(id)?;
        self.playlist_detail_by_uuid(id).await
    }

    async fn search(&self, provider: ProviderId, query: &str) -> Result<SearchResults, String> {
        check_provider(provider)?;
        let query = query.trim();
        if query.is_empty() {
            return Err("search query must not be empty".to_string());
        }
        let client = self.ready_client()?;
        let mut search = SearchQuery::new(query);
        search.limit = Some(50);
        search.search_types = Some(vec![
            ResourceType::Track,
            ResourceType::Album,
            ResourceType::Playlist,
        ]);
        let results = client
            .search(search)
            .await
            .map_err(|error| self.provider_error(&error))?;
        let tracks = results
            .tracks
            .items
            .iter()
            .map(|track| track_from_tidal(track, None))
            .collect();
        let mut playlists: Vec<Playlist> = results
            .albums
            .items
            .iter()
            .map(playlist_from_album)
            .collect();
        playlists.extend(results.playlists.items.iter().map(playlist_from_tidal));
        Ok(SearchResults { tracks, playlists })
    }

    async fn track_detail(&self, provider: ProviderId, id: &str) -> Result<TrackDetail, String> {
        check_provider(provider)?;
        let track_id = parse_track_id(id)?;
        let client = self.ready_client()?;
        let track = client
            .track(track_id)
            .await
            .map_err(|error| self.provider_error(&error))?;
        Ok(TrackDetail {
            track: track_from_tidal(&track, None),
            description: None,
        })
    }

    async fn set_offline(&self, enabled: bool) -> Result<(), String> {
        self.state.offline.store(enabled, Ordering::SeqCst);
        if enabled {
            self.cancel_pending_login();
            let _guard = self.state.session_lock.lock().unwrap();
        }
        Ok(())
    }

    async fn create_playlist(
        &self,
        _request: &recvrd_api::CreatePlaylistRequest,
    ) -> Result<Playlist, PlaylistEditError> {
        Err(PlaylistEditError::Invalid(READ_ONLY.to_string()))
    }

    async fn update_playlist(
        &self,
        _id: &str,
        _request: &recvrd_api::UpdatePlaylistRequest,
    ) -> Result<Playlist, PlaylistEditError> {
        Err(PlaylistEditError::Invalid(READ_ONLY.to_string()))
    }

    async fn delete_playlist(&self, _id: &str) -> Result<(), PlaylistEditError> {
        Err(PlaylistEditError::Invalid(READ_ONLY.to_string()))
    }

    async fn add_playlist_tracks(
        &self,
        _id: &str,
        _track_ids: &[String],
    ) -> Result<Vec<Track>, PlaylistEditError> {
        Err(PlaylistEditError::Invalid(READ_ONLY.to_string()))
    }

    async fn remove_playlist_tracks(
        &self,
        _id: &str,
        _indices: &[usize],
    ) -> Result<Vec<Track>, PlaylistEditError> {
        Err(PlaylistEditError::Invalid(READ_ONLY.to_string()))
    }

    async fn move_playlist_track(
        &self,
        _id: &str,
        _from: usize,
        _to: usize,
    ) -> Result<Vec<Track>, PlaylistEditError> {
        Err(PlaylistEditError::Invalid(READ_ONLY.to_string()))
    }

    async fn set_track_like(
        &self,
        provider: ProviderId,
        track_id: &str,
        liked: bool,
    ) -> Result<(), PlaylistEditError> {
        if provider != ProviderId::Tidal {
            return Err(PlaylistEditError::Invalid(format!(
                "provider {provider} is not TIDAL"
            )));
        }
        let track_id = parse_track_id(track_id).map_err(PlaylistEditError::Invalid)?;
        let client = self.ready_client().map_err(|error| {
            if error == LOGIN_REQUIRED {
                PlaylistEditError::AuthExpired(error)
            } else {
                PlaylistEditError::Upstream(error)
            }
        })?;
        let result = if liked {
            client.add_favorite_track(track_id).await
        } else {
            client.remove_favorite_track(track_id).await
        };
        result.map_err(|error| {
            let message = self.provider_error(&error);
            if message.contains("session expired") || message.contains("login is required") {
                PlaylistEditError::AuthExpired(message)
            } else {
                PlaylistEditError::Upstream(message)
            }
        })
    }
}

#[async_trait]
impl SourceResolver for TidalProvider {
    async fn resolve(&self, track: &CoreTrack) -> Result<Option<TrackSource>, String> {
        if track.provider != ProviderId::Tidal {
            return Ok(None);
        }
        let track_id = parse_track_id(&track.track_id)?;
        self.resolve_track(track_id).await.map(Some)
    }
}

#[async_trait]
impl TrackDownloader for TidalProvider {
    async fn download(
        &self,
        _track: &CoreTrack,
        _output: &Path,
        _progress: &(dyn Fn(usize) + Send + Sync),
    ) -> Result<(), DownloadError> {
        Err(DownloadError::BackendFailed(
            "TIDAL tracks stream only and do not download".to_string(),
        ))
    }
}

#[async_trait]
impl CoverFetcher for TidalProvider {
    async fn fetch(&self, key: &TrackKey) -> Option<Vec<u8>> {
        if key.provider != ProviderId::Tidal || !key.validate() {
            return None;
        }
        if self.state.offline.load(Ordering::SeqCst) {
            return None;
        }
        let track_id = key.id.parse::<u64>().ok()?;
        let client = self.ready_client().ok()?;
        let track = match client.track(track_id).await {
            Ok(track) => track,
            Err(error) => {
                self.provider_error(&error);
                return None;
            }
        };
        let url = cover_url(track.album.cover.as_deref())?;
        let mut response = self.http.get(url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("image/"))
        {
            return None;
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_COVER_BYTES as u64)
        {
            return None;
        }
        let bytes = read_limited_body(&mut response, MAX_COVER_BYTES).await?;
        (bytes.len() >= MIN_COVER_BYTES).then_some(bytes)
    }
}

/// Read a response body up to a fixed byte cap.
async fn read_limited_body(response: &mut reqwest::Response, max: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        let next = bytes.len().checked_add(chunk.len())?;
        if next > max {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

fn check_provider(provider: ProviderId) -> Result<(), String> {
    if provider == ProviderId::Tidal {
        Ok(())
    } else {
        Err(format!("provider {provider} is not TIDAL"))
    }
}

/// Parse a numeric TIDAL ID. The ID rule rejects path text
/// before the ID reaches a request URL.
fn parse_track_id(id: &str) -> Result<u64, String> {
    if !ProviderId::Tidal.validate_id(id) {
        return Err(format!("invalid TIDAL ID {id:?}"));
    }
    id.parse::<u64>()
        .map_err(|_| format!("invalid TIDAL ID {id:?}"))
}

/// Check a TIDAL playlist ID. Playlist IDs are UUIDs. The rule
/// rejects path text before the ID reaches a request URL.
fn check_playlist_id(id: &str) -> Result<(), String> {
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(format!("invalid TIDAL playlist ID {id:?}"))
    }
}

fn audio_quality(quality: TidalQuality) -> AudioQuality {
    match quality {
        TidalQuality::Low => AudioQuality::Low,
        TidalQuality::High => AudioQuality::High,
        TidalQuality::Lossless => AudioQuality::Lossless,
    }
}

/// True when a lower quality can serve the track. The account or
/// the track does not offer the requested quality.
fn quality_fallback(error: &TidalError) -> bool {
    match error {
        TidalError::TrackQualityNotAvailable => true,
        TidalError::TidalApiError(api) => api.user_message.to_ascii_lowercase().contains("quality"),
        _ => false,
    }
}

/// A manifest parse failure. `fallback` is true when a lower
/// quality can still serve a plain stream.
#[derive(Debug)]
struct ManifestError {
    message: String,
    fallback: bool,
}

/// The BTS manifest body. TIDAL serves it for LOW, HIGH and
/// LOSSLESS quality.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BtsManifest {
    mime_type: String,
    #[serde(default)]
    codecs: String,
    #[serde(default)]
    encryption_type: String,
    urls: Vec<String>,
}

/// Build the stream source from a playback manifest. Only the
/// BTS manifest plays in the MVP. It holds one progressive URL.
/// A DASH manifest needs segmented playback, which is later
/// work.
fn source_from_manifest(mime_type: &str, manifest: &str) -> Result<TrackSource, ManifestError> {
    let kind = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if kind != "application/vnd.tidal.bts" {
        return Err(ManifestError {
            message: format!("TIDAL sent a {kind} manifest. Recvrd plays the BTS manifest only."),
            fallback: true,
        });
    }
    if manifest.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError {
            message: "TIDAL sent a manifest that is too large.".to_string(),
            fallback: false,
        });
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(manifest.as_bytes())
        .map_err(|_| ManifestError {
            message: "TIDAL sent a manifest the daemon cannot decode".to_string(),
            fallback: false,
        })?;
    let bts: BtsManifest = serde_json::from_slice(&decoded).map_err(|_| ManifestError {
        message: "TIDAL sent a manifest the daemon cannot read".to_string(),
        fallback: false,
    })?;
    let encryption = bts.encryption_type.trim();
    if !encryption.is_empty() && !encryption.eq_ignore_ascii_case("NONE") {
        return Err(ManifestError {
            message: "TIDAL sent an encrypted stream. Recvrd cannot play it.".to_string(),
            fallback: true,
        });
    }
    let url = bts.urls.into_iter().next().ok_or(ManifestError {
        message: "TIDAL sent a manifest with no stream URL".to_string(),
        fallback: false,
    })?;
    validate_stream_url(&url)?;
    let mime = if bts.mime_type.trim().is_empty() {
        None
    } else {
        Some(bts.mime_type)
    };
    let _ = bts.codecs;
    Ok(TrackSource {
        url,
        mime,
        length: None,
        seekable: true,
        kind: MediaKind::Audio,
    })
}

fn validate_stream_url(value: &str) -> Result<(), ManifestError> {
    let invalid = || ManifestError {
        message: "TIDAL sent a stream URL outside its network.".to_string(),
        fallback: false,
    };
    let url = reqwest::Url::parse(value).map_err(|_| invalid())?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let tidal_host = host == "tidal.com" || host.ends_with(".tidal.com");
    let valid = url.scheme() == "https"
        && tidal_host
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none();
    if valid { Ok(()) } else { Err(invalid()) }
}

fn safe_tidal_url(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let url = reqwest::Url::parse(trimmed).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let valid = url.scheme() == "https"
        && (host == "tidal.com" || host.ends_with(".tidal.com"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none();
    valid.then(|| trimmed.to_string())
}

fn safe_http_url(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let url = reqwest::Url::parse(trimmed).ok()?;
    ((url.scheme() == "http" || url.scheme() == "https") && url.host().is_some())
        .then(|| trimmed.to_string())
}

fn bounded_text(value: &str) -> String {
    let text: String = value
        .trim()
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if text.chars().count() <= MAX_ERROR_CHARS {
        text
    } else {
        let mut short: String = text.chars().take(MAX_ERROR_CHARS).collect();
        short.push_str("...");
        short
    }
}

/// Map a TIDAL error to clear text. The text never holds a
/// token, a credential or a signed URL.
fn map_error(error: &TidalError) -> String {
    match error {
        TidalError::UserAuthenticationRequired
        | TidalError::NoAccessTokenAvailable
        | TidalError::NoAuthzToken => LOGIN_REQUIRED.to_string(),
        TidalError::RateLimitBackoffExceeded(_) => {
            "TIDAL rate limit reached. Wait and try again.".to_string()
        }
        TidalError::TrackQualityNotAvailable => {
            "TIDAL does not offer this track at a quality recvrd can play".to_string()
        }
        TidalError::DeviceAuthorizationTimeout => {
            "The TIDAL login code expired. Start the login again.".to_string()
        }
        TidalError::DeviceAuthorizationDenied(_) => {
            "TIDAL refused the login. Check the account and start again.".to_string()
        }
        TidalError::OAuth { error, .. } if error == "invalid_client" => {
            "TIDAL refused the client credentials. Check tidal.client_id and tidal.client_secret."
                .to_string()
        }
        TidalError::OAuth { error, .. } if error == "invalid_grant" || error == "invalid_token" => {
            "The TIDAL session expired. Log in again from the web UI.".to_string()
        }
        TidalError::OAuth { description, .. } if !description.trim().is_empty() => {
            format!("TIDAL refused the login: {}", bounded_text(description))
        }
        TidalError::OAuth { .. } => {
            "TIDAL refused the login. Check the credentials and start again.".to_string()
        }
        TidalError::ClientSecretRequired => "tidal.client_secret is not set".to_string(),
        TidalError::TidalApiError(api) => match api.status {
            401 => "The TIDAL session expired. Log in again from the web UI.".to_string(),
            403 => "TIDAL refused the request. The supplied credentials may not allow this action."
                .to_string(),
            404 => "TIDAL does not have this item".to_string(),
            429 => "TIDAL rate limit reached. Wait and try again.".to_string(),
            _ if api.user_message.trim().is_empty() => {
                format!("TIDAL request failed with status {}", api.status)
            }
            _ => format!("TIDAL request failed: {}", bounded_text(&api.user_message)),
        },
        TidalError::Http(_) => {
            "The TIDAL request did not reach the network. Check the connection.".to_string()
        }
        _ => "The TIDAL request failed".to_string(),
    }
}

fn is_auth_failure(error: &TidalError) -> bool {
    match error {
        TidalError::UserAuthenticationRequired
        | TidalError::NoAccessTokenAvailable
        | TidalError::NoAuthzToken => true,
        TidalError::TidalApiError(api) => api.status == 401,
        TidalError::OAuth { error, .. } => matches!(
            error.as_str(),
            "invalid_grant" | "invalid_token" | "invalid_client" | "unauthorized_client"
        ),
        _ => false,
    }
}

/// Load the saved session. A missing or unreadable file means
/// no session. The file content never reaches the log.
fn load_session(path: &Path) -> Option<Authz> {
    if !restrict_session_permissions(path) {
        return None;
    }
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.len() > MAX_SESSION_BYTES {
        log::warn!("the TIDAL session file is too large; log in again");
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Authz>(&text) {
        Ok(authz) if authz.user_id.is_some() && !authz.access_token.trim().is_empty() => {
            Some(authz)
        }
        Ok(_) => {
            log::warn!("the TIDAL session file holds no user session");
            None
        }
        Err(_) => {
            log::warn!("the TIDAL session file is unreadable; log in again");
            None
        }
    }
}

#[cfg(unix)]
fn restrict_session_permissions(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::metadata(path) else {
        return true;
    };
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 == 0 {
        return true;
    }
    log::warn!("the TIDAL session file is accessible to other users; restricting it to the owner");
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        log::warn!("could not restrict the TIDAL session file: {error}");
        return false;
    }
    true
}

#[cfg(not(unix))]
fn restrict_session_permissions(_path: &Path) -> bool {
    true
}

fn remove_session_files(path: &Path) -> Result<(), String> {
    for file in [path.to_path_buf(), path.with_extension("json.tmp")] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("could not delete the TIDAL session file: {error}"));
            }
        }
    }
    Ok(())
}

/// Save the session with owner-only permissions. The write goes
/// to a temporary file first, then renames over the old file.
fn save_session(path: &Path, authz: &Authz) -> Result<(), String> {
    let text = serde_json::to_string(authz)
        .map_err(|error| format!("could not encode the TIDAL session: {error}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let temp = path.with_extension("json.tmp");
    if let Err(error) = write_owner_only(&temp, &text) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not replace {}: {error}", path.display()));
    }
    Ok(())
}

/// Write a file with owner-only permissions on Unix.
fn write_owner_only(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        // An existing temporary file keeps its old permissions.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("could not set permissions on {}: {error}", path.display()))?;
    }
    Ok(())
}

/// Build the cover image URL for a TIDAL image ID.
fn cover_url(cover: Option<&str>) -> Option<String> {
    let cover = cover?;
    let valid = (1..=64).contains(&cover.len())
        && cover
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    valid.then(|| {
        format!(
            "https://resources.tidal.com/images/{}/640x640.jpg",
            cover.replace('-', "/")
        )
    })
}

fn artist_names(artists: &[tidalrs::ArtistSummary]) -> String {
    artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn track_from_tidal(track: &TidalTrack, liked: Option<bool>) -> Track {
    let title = match &track.version {
        Some(version) if !version.is_empty() => format!("{} ({version})", track.title),
        _ => track.title.clone(),
    };
    Track {
        provider: ProviderId::Tidal,
        track_id: track.id.to_string(),
        title,
        artist: artist_names(&track.artists),
        album: track.album.title.clone(),
        duration: format_duration_secs(u64::from(track.duration)),
        // The source stays empty. The provider resolves a fresh
        // stream URL at play time.
        source: None,
        formats: Vec::new(),
        metadata: Some(Box::new(TrackMetadata {
            image_url: cover_url(track.album.cover.as_deref()),
            published_at: track.album.release_date.clone(),
            website_url: track.url.as_deref().and_then(safe_http_url),
            year: track
                .album
                .release_date
                .as_deref()
                .and_then(|date| date.get(..4))
                .and_then(|year| year.parse().ok()),
            track_number: Some(track.track_number),
            ..Default::default()
        })),
        cached: false,
        liked,
    }
}

fn playlist_from_album(album: &Album) -> Playlist {
    Playlist {
        id: format!("{ALBUM_PREFIX}{}", album.id),
        name: album.title.clone(),
        subtitle: artist_names(&album.artists),
        image_url: album
            .cover_url(640, 640)
            .and_then(|url| safe_http_url(&url)),
        author: Some(artist_names(&album.artists)),
        item_count: Some(album.number_of_tracks),
        ..Default::default()
    }
}

fn playlist_from_tidal(playlist: &TidalPlaylist) -> Playlist {
    let image_url = playlist
        .custom_image_url
        .as_deref()
        .and_then(safe_http_url)
        .or_else(|| {
            playlist
                .square_image_url(640)
                .and_then(|url| safe_http_url(&url))
        })
        .or_else(|| {
            playlist
                .image_url(640, 640)
                .and_then(|url| safe_http_url(&url))
        });
    Playlist {
        id: playlist.uuid.clone(),
        name: playlist.title.clone(),
        subtitle: format!("{} tracks", playlist.number_of_tracks),
        image_url,
        description: (!playlist.description.is_empty()).then(|| playlist.description.clone()),
        item_count: Some(playlist.number_of_tracks),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Handler = Arc<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

    /// A local mock for the TIDAL API and auth endpoints. The
    /// handler receives the request line and body.
    struct Mock {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn mock(handler: Handler) -> Mock {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break None;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if let Some(pos) =
                            buffer.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break Some(pos + 4);
                        }
                    };
                    let Some(header_end) = header_end else {
                        return;
                    };
                    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    while buffer.len() < header_end + content_length {
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                    let request_line = headers.lines().next().unwrap_or_default().to_string();
                    let body = String::from_utf8_lossy(&buffer[header_end..]).to_string();
                    recorded.lock().unwrap().push(request_line.clone());
                    let (status, response_body) = handler(&request_line, &body);
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                        response_body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Mock {
            base_url,
            requests,
            handle,
        }
    }

    fn track_json(id: u64, title: &str) -> String {
        format!(
            r#"{{"id":{id},"trackNumber":1,"artists":[{{"id":7,"name":"The Artist","picture":null}}],
            "album":{{"id":99,"title":"The Album","cover":"aaaa-bbbb","releaseDate":"2020-01-02"}},
            "audioQuality":"LOSSLESS","duration":213,"explicit":false,"isrc":null,
            "popularity":50,"title":"{title}","version":null,"mediaMetadata":null,
            "copyright":null,"url":"https://tidal.com/track/{id}","bpm":null,"upload":false}}"#
        )
    }

    fn album_json() -> String {
        r#"{"id":99,"artists":[{"id":7,"name":"The Artist","picture":null}],
        "audioQuality":"LOSSLESS","duration":426,"explicit":false,"title":"The Album",
        "popularity":50,"mediaMetadata":null,"cover":"aaaa-bbbb","videoCover":null,
        "vibrantColor":null,"releaseDate":"2020-01-02","streamStartDate":null,
        "copyright":null,"numberOfTracks":2,"numberOfVideos":0,"numberOfVolumes":1,
        "upc":null,"url":"https://tidal.com/album/99","version":null,"type":"ALBUM",
        "adSupportedStreamReady":true,"allowStreaming":true,"djReady":true,
        "payToStream":false,"premiumStreamingOnly":false,"stemReady":false,"streamReady":true,
        "audioModes":["STEREO"]}"#
            .to_string()
    }

    fn playlist_json() -> String {
        r#"{"uuid":"12345678-1234-1234-1234-123456789abc","title":"My List",
        "url":"https://tidal.com/playlist/12345678","creator":{"id":42},
        "description":"A list","numberOfTracks":1,"numberOfVideos":0,"duration":213,
        "popularity":10,"lastUpdated":"2026-01-01T00:00:00.000+0000",
        "created":"2026-01-01T00:00:00.000+0000","lastItemAddedAt":null,
        "type":"USER","publicPlaylist":false,"image":null,"squareImage":"cccc-dddd",
        "customImageUrl":null,"promotedArtists":null,"etag":null}"#
            .to_string()
    }

    fn list_json(items: &[String]) -> String {
        format!(
            r#"{{"items":[{}],"offset":0,"limit":100,"totalNumberOfItems":{}}}"#,
            items.join(","),
            items.len()
        )
    }

    fn user_json() -> String {
        r#"{"acceptedEULA":true,"accountLinkCreated":false,"address":null,
        "appleUid":null,"channelId":1,"city":null,"countryCode":"US","created":1,
        "email":"user@example.com","emailVerified":true,"facebookUid":null,
        "firstName":"Test","fullName":"Test User","googleUid":null,"lastName":"User",
        "newUser":false,"nickname":null,"parentId":0,"phoneNumber":null,
        "postalcode":null,"updated":1,"usState":null,"userId":42,"username":"test"}"#
            .to_string()
    }

    fn token_json() -> String {
        format!(
            r#"{{"access_token":"access","clientName":"recvrd","expires_in":3600,
            "refresh_token":"refresh","scope":"r_usr w_usr","token_type":"Bearer",
            "user":{},"user_id":42}}"#,
            user_json()
        )
    }

    fn config() -> TidalConfig {
        TidalConfig {
            client_id: Some("client-id".to_string()),
            client_secret: Some("client-secret".to_string()),
            quality: TidalQuality::Lossless,
        }
    }

    /// A provider with a saved session, pointed at the mock.
    fn provider_with_session(dir: &Path, base_url: &str) -> TidalProvider {
        let session_path = dir.join("tidal-session.json");
        save_session(
            &session_path,
            &Authz::new(
                "access".to_string(),
                Some("refresh".to_string()),
                Some(42),
                Some("US".to_string()),
                Some(4_102_444_800),
            ),
        )
        .unwrap();
        TidalProvider::new(&config(), session_path)
            .unwrap()
            .with_base_urls(base_url.to_string(), base_url.to_string())
    }

    #[test]
    fn manifest_parses_bts_and_rejects_dash() {
        let body = r#"{"mimeType":"audio/flac","codecs":"flac","encryptionType":"NONE","urls":["https://amz-pr-fa.audio.tidal.com/a.flac?sig=1"]}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(body);
        let source = source_from_manifest("application/vnd.tidal.bts", &encoded).unwrap();
        assert_eq!(source.url, "https://amz-pr-fa.audio.tidal.com/a.flac?sig=1");
        assert_eq!(source.mime.as_deref(), Some("audio/flac"));
        assert!(source.seekable);

        let dash = source_from_manifest("application/dash+xml", &encoded).unwrap_err();
        assert!(dash.fallback);

        let encrypted = base64::engine::general_purpose::STANDARD.encode(
            r#"{"mimeType":"audio/mp4","codecs":"mp4a","encryptionType":"WIDEVINE","urls":["https://amz-pr-fa.audio.tidal.com/a"]}"#,
        );
        let error = source_from_manifest("application/vnd.tidal.bts", &encrypted).unwrap_err();
        assert!(error.fallback);
        assert!(error.message.contains("encrypted"));

        let broken = source_from_manifest("application/vnd.tidal.bts", "not-base64!").unwrap_err();
        assert!(!broken.fallback);

        for url in [
            "https://example.com/a.flac",
            "http://amz-pr-fa.audio.tidal.com/a.flac",
            "https://user:pass@amz-pr-fa.audio.tidal.com/a.flac",
            "https://amz-pr-fa.audio.tidal.com:8443/a.flac",
        ] {
            let body = format!(
                r#"{{"mimeType":"audio/flac","codecs":"flac","encryptionType":"NONE","urls":["{url}"]}}"#
            );
            let encoded = base64::engine::general_purpose::STANDARD.encode(body);
            let error = source_from_manifest("application/vnd.tidal.bts", &encoded).unwrap_err();
            assert!(!error.fallback, "{url}");
            assert!(error.message.contains("outside"), "{url}");
        }

        let huge = "A".repeat(MAX_MANIFEST_BYTES + 1);
        let error = source_from_manifest("application/vnd.tidal.bts", &huge).unwrap_err();
        assert!(!error.fallback);
        assert!(error.message.contains("too large"));
    }

    #[test]
    fn cover_and_metadata_urls_are_validated() {
        assert_eq!(
            cover_url(Some("aaaa-bbbb")),
            Some("https://resources.tidal.com/images/aaaa/bbbb/640x640.jpg".to_string())
        );
        assert!(cover_url(Some("")).is_none());
        assert!(cover_url(Some("../evil")).is_none());
        assert!(cover_url(Some("aaaa?x")).is_none());

        assert_eq!(
            safe_http_url("https://tidal.com/track/1"),
            Some("https://tidal.com/track/1".to_string())
        );
        assert!(safe_http_url("javascript:alert(1)").is_none());
        assert!(safe_http_url("file:///etc/passwd").is_none());
        assert!(safe_tidal_url("https://link.tidal.com/ABCD").is_some());
        assert!(safe_tidal_url("https://example.com/ABCD").is_none());
    }

    #[tokio::test]
    async fn cover_body_reader_enforces_a_size_cap() {
        let mock = mock(Arc::new(|_request: &str, _body: &str| {
            (200, "0123456789".to_string())
        }))
        .await;
        let client = reqwest::Client::new();
        let mut response = client.get(&mock.base_url).send().await.unwrap();
        assert_eq!(
            read_limited_body(&mut response, 100).await.unwrap(),
            b"0123456789"
        );
        let mut response = client.get(&mock.base_url).send().await.unwrap();
        assert!(read_limited_body(&mut response, 4).await.is_none());
    }

    #[tokio::test]
    async fn tidal_http_client_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let http =
            build_http_client(Duration::from_millis(100), Duration::from_millis(100)).unwrap();
        let started = Instant::now();
        let error = http
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.abort();
    }

    #[tokio::test]
    async fn quality_falls_back_to_a_lower_tier() {
        let manifest = base64::engine::general_purpose::STANDARD.encode(
            r#"{"mimeType":"audio/mp4","codecs":"mp4a.40.2","encryptionType":"NONE","urls":["https://amz-pr-fa.audio.tidal.com/a.mp4"]}"#,
        );
        let mock = mock(Arc::new(move |request: &str, _body: &str| {
            if request.contains("audioquality=LOSSLESS") {
                (
                    400,
                    r#"{"status":400,"subStatus":4005,"userMessage":"Quality not available"}"#
                        .to_string(),
                )
            } else {
                (
                    200,
                    format!(
                        r#"{{"albumPeakAmplitude":1.0,"albumReplayGain":0.0,
                        "assetPresentation":"FULL","audioMode":"STEREO","audioQuality":"HIGH",
                        "bitDepth":null,"manifest":"{manifest}","manifestHash":"x",
                        "manifestMimeType":"application/vnd.tidal.bts","sampleRate":44100,
                        "trackId":123,"trackPeakAmplitude":1.0,"trackReplayGain":0.0}}"#
                    ),
                )
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_with_session(dir.path(), &mock.base_url);
        let track = CoreTrack {
            provider: ProviderId::Tidal,
            track_id: "123".to_string(),
            ..Default::default()
        };
        let source = provider.resolve(&track).await.unwrap().unwrap();
        assert_eq!(source.url, "https://amz-pr-fa.audio.tidal.com/a.mp4");
        let requests = mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("playbackinfopostpaywall"));
        assert!(requests[0].contains("LOSSLESS"));
        assert!(requests[1].contains("HIGH"));
    }

    #[tokio::test]
    async fn search_maps_tracks_albums_and_playlists() {
        let mock = mock(Arc::new(|request: &str, _body: &str| {
            assert!(request.contains("/search/top-hits"), "{request}");
            (
                200,
                format!(
                    r#"{{"albums":{},"artists":{},"tracks":{},"playlists":{}}}"#,
                    list_json(&[album_json()]),
                    list_json(&[]),
                    list_json(&[track_json(123, "Song")]),
                    list_json(&[playlist_json()])
                ),
            )
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_with_session(dir.path(), &mock.base_url);
        let results = provider.search(ProviderId::Tidal, "song").await.unwrap();
        assert_eq!(results.tracks.len(), 1);
        assert_eq!(results.tracks[0].provider, ProviderId::Tidal);
        assert_eq!(results.tracks[0].track_id, "123");
        assert_eq!(results.tracks[0].artist, "The Artist");
        assert!(results.tracks[0].source.is_none());
        assert_eq!(results.playlists.len(), 2);
        assert_eq!(results.playlists[0].id, "album:99");
        assert_eq!(
            results.playlists[1].id,
            "12345678-1234-1234-1234-123456789abc"
        );
    }

    #[tokio::test]
    async fn playlists_list_favorites_first_and_details_load() {
        let mock = mock(Arc::new(|request: &str, _body: &str| {
            if request.contains("/favorites/tracks") {
                let favorite = format!(
                    r#"{{"created":"2026-01-01T00:00:00.000+0000","item":{}}}"#,
                    track_json(123, "Song")
                );
                (200, list_json(&[favorite]))
            } else if request.contains("/users/42/playlists") {
                (200, list_json(&[playlist_json()]))
            } else if request.contains("/albums/99/tracks") {
                (
                    200,
                    list_json(&[track_json(123, "One"), track_json(124, "Two")]),
                )
            } else if request.contains("/albums/99") {
                (200, album_json())
            } else if request.contains("/playlists/12345678-1234-1234-1234-123456789abc/tracks") {
                (200, list_json(&[track_json(123, "Song")]))
            } else if request.contains("/playlists/12345678-1234-1234-1234-123456789abc") {
                (200, playlist_json())
            } else {
                (
                    404,
                    r#"{"status":404,"subStatus":404,"userMessage":"no"}"#.to_string(),
                )
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_with_session(dir.path(), &mock.base_url);

        let playlists = provider.playlists(ProviderId::Tidal).await.unwrap();
        assert_eq!(playlists[0].id, "favorites");
        assert_eq!(playlists[0].item_count, Some(1));
        assert_eq!(playlists[1].name, "My List");

        let favorites = provider
            .playlist_detail(ProviderId::Tidal, "favorites")
            .await
            .unwrap();
        assert_eq!(favorites.tracks[0].liked, Some(true));

        let album = provider
            .playlist_detail(ProviderId::Tidal, "album:99")
            .await
            .unwrap();
        assert_eq!(album.playlist.name, "The Album");
        assert_eq!(album.tracks.len(), 2);
        assert_eq!(album.tracks[0].title, "One");

        let playlist = provider
            .playlist_detail(ProviderId::Tidal, "12345678-1234-1234-1234-123456789abc")
            .await
            .unwrap();
        assert_eq!(playlist.tracks.len(), 1);

        let invalid = provider
            .playlist_detail(ProviderId::Tidal, "../etc")
            .await
            .unwrap_err();
        assert!(invalid.contains("invalid TIDAL playlist ID"));
    }

    #[tokio::test]
    async fn device_login_polls_and_saves_the_session() {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let calls = token_calls.clone();
        let mock = mock(Arc::new(move |request: &str, _body: &str| {
            if request.contains("/oauth2/device_authorization") {
                (
                    200,
                    r#"{"verificationUriComplete":"link.tidal.com/ABCD","deviceCode":"device",
                    "expiresIn":60,"userCode":"ABCD","interval":1}"#
                        .to_string(),
                )
            } else if request.contains("/oauth2/token") {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        400,
                        r#"{"status":400,"error":"authorization_pending","sub_status":0,"error_description":"pending"}"#
                            .to_string(),
                    )
                } else {
                    (200, token_json())
                }
            } else {
                (404, "{}".to_string())
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("tidal-session.json");
        let provider = TidalProvider::new(&config(), session_path.clone())
            .unwrap()
            .with_base_urls(mock.base_url.clone(), mock.base_url.clone());
        assert_eq!(
            provider.auth_status(ProviderId::Tidal).unwrap().state,
            AuthState::Missing
        );

        let status = provider.start_login().await.unwrap();
        assert_eq!(status.state, TidalLoginState::Pending);
        assert_eq!(status.user_code.as_deref(), Some("ABCD"));
        assert_eq!(
            status.verification_url.as_deref(),
            Some("https://link.tidal.com/ABCD")
        );

        for _ in 0..50 {
            if provider.login_status().state == TidalLoginState::LoggedIn {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(provider.login_status().state, TidalLoginState::LoggedIn);
        assert!(session_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&session_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let status = provider.logout();
        assert_eq!(status.state, TidalLoginState::LoggedOut);
        assert!(!session_path.exists());
    }

    #[tokio::test]
    async fn no_session_and_offline_block_calls() {
        let mock = mock(Arc::new(|_request: &str, _body: &str| {
            (200, "{}".to_string())
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = TidalProvider::new(&config(), dir.path().join("tidal-session.json"))
            .unwrap()
            .with_base_urls(mock.base_url.clone(), mock.base_url.clone());
        let error = provider
            .search(ProviderId::Tidal, "song")
            .await
            .unwrap_err();
        assert_eq!(error, LOGIN_REQUIRED);
        assert!(mock.requests.lock().unwrap().is_empty());

        let provider = provider_with_session(dir.path(), &mock.base_url);
        provider.set_offline(true).await.unwrap();
        let error = provider
            .search(ProviderId::Tidal, "song")
            .await
            .unwrap_err();
        assert_eq!(error, OFFLINE);
        assert!(provider.start_login().await.is_err());
    }

    #[tokio::test]
    async fn likes_use_favorites_and_downloads_refuse() {
        let mock = mock(Arc::new(|_request: &str, _body: &str| {
            (200, "{}".to_string())
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let provider = provider_with_session(dir.path(), &mock.base_url);
        provider
            .set_track_like(ProviderId::Tidal, "123", true)
            .await
            .unwrap();
        provider
            .set_track_like(ProviderId::Tidal, "123", false)
            .await
            .unwrap();
        let requests = mock.requests.lock().unwrap().clone();
        assert!(
            requests[0].starts_with("POST /users/42/favorites/tracks"),
            "{requests:?}"
        );
        assert!(
            requests[1].starts_with("DELETE /users/42/favorites/tracks/123"),
            "{requests:?}"
        );

        let track = CoreTrack {
            provider: ProviderId::Tidal,
            track_id: "123".to_string(),
            ..Default::default()
        };
        let error = provider
            .download(&track, Path::new("/tmp/nope"), &|_| {})
            .await
            .unwrap_err();
        assert!(error.to_string().contains("stream only"));
    }

    #[test]
    fn unconfigured_provider_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let error = TidalProvider::new(&TidalConfig::default(), dir.path().join("s.json"))
            .err()
            .unwrap();
        assert!(error.contains("must both be set"));
    }

    #[test]
    fn oauth_errors_keep_the_description() {
        let error = TidalError::OAuth {
            error: "invalid_request".to_string(),
            description: "Client is not a Limited Input Device client".to_string(),
        };
        assert_eq!(
            map_error(&error),
            "TIDAL refused the login: Client is not a Limited Input Device client"
        );

        let invalid_client = TidalError::OAuth {
            error: "invalid_client".to_string(),
            description: "ignored".to_string(),
        };
        assert!(map_error(&invalid_client).contains("client credentials"));

        let invalid_grant = TidalError::OAuth {
            error: "invalid_grant".to_string(),
            description: "Invalid refresh token".to_string(),
        };
        assert!(map_error(&invalid_grant).contains("session expired"));
        assert!(is_auth_failure(&invalid_grant));

        let long = TidalError::OAuth {
            error: "invalid_request".to_string(),
            description: "x".repeat(500),
        };
        assert!(map_error(&long).chars().count() <= MAX_ERROR_CHARS + 32);
    }

    #[tokio::test]
    async fn expired_session_invalidates_and_reports_expired_auth() {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let calls = token_calls.clone();
        let mock = mock(Arc::new(move |request: &str, _body: &str| {
            if request.contains("/oauth2/token") {
                calls.fetch_add(1, Ordering::SeqCst);
                (
                    400,
                    r#"{"status":400,"error":"invalid_grant","sub_status":0,
                    "error_description":"Invalid refresh token"}"#
                        .to_string(),
                )
            } else {
                (
                    401,
                    r#"{"status":401,"subStatus":11003,"userMessage":"Token expired"}"#.to_string(),
                )
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("tidal-session.json");
        save_session(
            &session_path,
            &Authz::new(
                "expired-access".to_string(),
                Some("refresh".to_string()),
                Some(42),
                Some("US".to_string()),
                Some(1),
            ),
        )
        .unwrap();
        let provider = TidalProvider::new(&config(), session_path.clone())
            .unwrap()
            .with_base_urls(mock.base_url.clone(), mock.base_url.clone());

        let error = provider
            .search(ProviderId::Tidal, "song")
            .await
            .unwrap_err();
        assert!(error.contains("session expired"), "{error}");
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        let auth = provider.auth_status(ProviderId::Tidal).unwrap();
        assert_eq!(auth.state, AuthState::Expired);
        assert_eq!(provider.login_status().state, TidalLoginState::Error);
        assert!(!session_path.exists());

        let requests = mock.requests.lock().unwrap().len();
        let error = provider
            .search(ProviderId::Tidal, "song")
            .await
            .unwrap_err();
        assert_eq!(error, LOGIN_REQUIRED);
        assert_eq!(mock.requests.lock().unwrap().len(), requests);
    }

    #[tokio::test]
    async fn offline_cancels_a_pending_login() {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let calls = token_calls.clone();
        let mock = mock(Arc::new(move |request: &str, _body: &str| {
            if request.contains("/oauth2/device_authorization") {
                (
                    200,
                    r#"{"verificationUriComplete":"link.tidal.com/ABCD","deviceCode":"device",
                    "expiresIn":60,"userCode":"ABCD","interval":1}"#
                        .to_string(),
                )
            } else if request.contains("/oauth2/token") {
                calls.fetch_add(1, Ordering::SeqCst);
                (200, token_json())
            } else {
                (404, "{}".to_string())
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("tidal-session.json");
        let provider = TidalProvider::new(&config(), session_path.clone())
            .unwrap()
            .with_base_urls(mock.base_url.clone(), mock.base_url.clone());
        assert_eq!(
            provider.start_login().await.unwrap().state,
            TidalLoginState::Pending
        );
        provider.set_offline(true).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(token_calls.load(Ordering::SeqCst), 0);
        assert_eq!(provider.login_status().state, TidalLoginState::LoggedOut);
        assert!(!session_path.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn logout_during_device_login_does_not_restore_a_pending_login() {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let calls = token_calls.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let mock = mock(Arc::new(move |request: &str, _body: &str| {
            if request.contains("/oauth2/device_authorization") {
                if let Some(sender) = started_tx.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                (
                    200,
                    r#"{"verificationUriComplete":"link.tidal.com/ABCD","deviceCode":"device",
                    "expiresIn":60,"userCode":"ABCD","interval":1}"#
                        .to_string(),
                )
            } else if request.contains("/oauth2/token") {
                calls.fetch_add(1, Ordering::SeqCst);
                (200, token_json())
            } else {
                (404, "{}".to_string())
            }
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("tidal-session.json");
        let provider = Arc::new(
            TidalProvider::new(&config(), session_path.clone())
                .unwrap()
                .with_base_urls(mock.base_url.clone(), mock.base_url.clone()),
        );
        let login = {
            let provider = provider.clone();
            tokio::spawn(async move { provider.start_login().await })
        };
        started_rx.await.unwrap();
        let status = provider.logout();
        assert_eq!(status.state, TidalLoginState::LoggedOut);
        release_tx.send(()).unwrap();
        let result = login.await.unwrap().unwrap();
        assert_eq!(result.state, TidalLoginState::LoggedOut);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(provider.login_status().state, TidalLoginState::LoggedOut);
        assert_eq!(token_calls.load(Ordering::SeqCst), 0);
        assert!(!session_path.exists());
    }

    #[test]
    fn session_file_permissions_are_restricted_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tidal-session.json");
        let authz = Authz::new(
            "access".to_string(),
            Some("refresh".to_string()),
            Some(42),
            Some("US".to_string()),
            Some(4_102_444_800),
        );
        std::fs::write(&path, serde_json::to_string(&authz).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let provider = TidalProvider::new(&config(), path.clone()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(provider.login_status().state, TidalLoginState::LoggedIn);
    }

    #[test]
    fn session_without_an_access_token_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tidal-session.json");
        let authz = Authz::new(
            String::new(),
            Some("refresh".to_string()),
            Some(42),
            Some("US".to_string()),
            Some(4_102_444_800),
        );
        std::fs::write(&path, serde_json::to_string(&authz).unwrap()).unwrap();
        let provider = TidalProvider::new(&config(), path).unwrap();
        assert_eq!(
            provider.auth_status(ProviderId::Tidal).unwrap().state,
            AuthState::Missing
        );
    }
}
