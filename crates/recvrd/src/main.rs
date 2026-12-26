use clap::{Parser, Subcommand};
use common_structs::{PlaybackMode, ProviderId, TrackKey};
use recvrd_api::{CacheCleanRequest, CacheCleanResult, CacheScope, MusicApi};
use recvrd_core::{
    AuthStatus, DaemonConfig, Downloader as ConfigDownloader, LocalPlaylistStore, Paths,
    PersistedState, PlaybackService, PlaybackSettingsStore, is_loopback_bind, resolve_auth,
};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

mod artwork;
mod audio;
mod cache;
mod downloads;
mod lastfm;
mod listenbrainz;
mod mcp;
mod mpris;
mod music;
mod podverse_sync;
mod providers;
mod scrobble;
mod server;
mod streams;
mod web;

use crate::{
    artwork::ArtworkCache,
    audio::RodioSink,
    cache::CacheService,
    downloads::{DownloadControl, DownloadService},
    providers::{
        CompositeCoverFetcher, CompositeDownloader, CompositeSourceResolver, ReloadableMusicApi,
    },
    streams::HttpStreamFactory,
};
use provider_local::LocalProvider;
use provider_podverse::PodverseProvider;
use provider_rss::RssProvider;
use provider_tidal::TidalProvider;
use provider_youtube::{YoutubeCoverFetcher, YoutubeDownloader};

/// Old environment names and their new names.
const LEGACY_ENV: [(&str, &str); 6] = [
    ("RECVRD_BIND", "YTERMUSICD_BIND"),
    ("RECVRD_PORT", "YTERMUSICD_PORT"),
    ("RECVRD_HEADERS", "YTERMUSICD_HEADERS"),
    ("RECVRD_CONFIG", "YTERMUSICD_CONFIG"),
    ("RECVRD_URL", "YTERMUSICD_URL"),
    ("RECVRD_DEBUG", "YTERMUSICD_DEBUG"),
];

/// Return the new environment values that come from an old name.
fn legacy_env_updates<F>(mut get: F) -> Vec<(&'static str, std::ffi::OsString)>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    let mut updates = Vec::new();
    for (new, old) in LEGACY_ENV {
        if get(new).is_none()
            && let Some(value) = get(old)
        {
            updates.push((new, value));
        }
    }
    updates
}

/// Copy old environment names to the new names when the new name is absent.
fn apply_legacy_env() {
    for (name, value) in legacy_env_updates(|name| std::env::var_os(name)) {
        // SAFETY: the process is single-threaded at this point.
        unsafe { std::env::set_var(name, value) };
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "recvrd",
    version,
    about = "Headless music daemon with a web UI, MPRIS and MCP"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the headless daemon
    Serve {
        /// Address to bind the HTTP API to
        #[arg(long, env = "RECVRD_BIND")]
        bind: Option<String>,
        /// Port for the HTTP API
        #[arg(long, env = "RECVRD_PORT")]
        port: Option<u16>,
        /// Path to the headers.txt file (Cookie + User-Agent)
        #[arg(long, env = "RECVRD_HEADERS")]
        headers: Option<PathBuf>,
        /// Path to config.toml
        #[arg(long, env = "RECVRD_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Run the stdio MCP proxy
    Mcp {
        /// Base URL of the running daemon
        #[arg(long, env = "RECVRD_URL")]
        url: Option<String>,
        /// Include the endpoint and the raw daemon response (truncated)
        /// in invalid-response errors, instead of only the serde error.
        /// Also settable with `RECVRD_DEBUG=true`.
        #[arg(long, env = "RECVRD_DEBUG")]
        debug: bool,
    },
    /// Manage the daemon cache
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
}

/// Cache actions.
#[derive(Debug, Subcommand)]
enum CacheCommand {
    /// Delete cached downloads and cover art
    Clean {
        /// What to delete
        #[arg(long, value_enum, default_value_t = CliCacheScope::All)]
        scope: CliCacheScope,
        /// Base URL of the running daemon
        #[arg(long, env = "RECVRD_URL")]
        url: Option<String>,
    },
}

/// Cache scope for the `cache clean` command.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum CliCacheScope {
    Downloads,
    Covers,
    #[default]
    All,
}

impl CliCacheScope {
    fn api_scope(self) -> CacheScope {
        match self {
            Self::Downloads => CacheScope::Downloads,
            Self::Covers => CacheScope::Covers,
            Self::All => CacheScope::All,
        }
    }
}

fn main() -> ExitCode {
    apply_legacy_env();
    let cli = Cli::parse();
    match cli.command {
        Command::Serve {
            bind,
            port,
            headers,
            config,
        } => match run_serve(bind, port, headers, config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("recvrd serve failed: {error}");
                ExitCode::FAILURE
            }
        },
        Command::Mcp { url, debug } => match run_mcp(url, debug) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("recvrd mcp failed: {error}");
                ExitCode::FAILURE
            }
        },
        Command::Cache { command } => match command {
            CacheCommand::Clean { scope, url } => match run_cache_clean(scope, url) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("recvrd cache clean failed: {error}");
                    ExitCode::FAILURE
                }
            },
        },
    }
}

fn run_mcp(url: Option<String>, debug: bool) -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(mcp::run(url, debug))
}

/// Clean the cache. When the daemon answers, the daemon cleans it:
/// it stops active downloads, keeps the current track, and resets
/// the queue statuses. When the daemon does not answer, the files
/// are cleaned directly from disk instead.
fn run_cache_clean(scope: CliCacheScope, url: Option<String>) -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(cache_clean(scope, url))
}

async fn cache_clean(scope: CliCacheScope, url: Option<String>) -> std::io::Result<()> {
    let url = url.unwrap_or_else(|| "http://127.0.0.1:8080".to_string());
    let api_url = format!("{}/api/cache/clean", url.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let request = CacheCleanRequest {
        scope: scope.api_scope(),
    };
    match client.post(&api_url).json(&request).send().await {
        Ok(response) => {
            if response.status().is_success() {
                let result: CacheCleanResult = response.json().await.map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                })?;
                print_clean_result(&result);
                Ok(())
            } else {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                Err(std::io::Error::other(format!(
                    "the daemon refused the clean: {status} {body}"
                )))
            }
        }
        Err(_) => {
            eprintln!(
                "The daemon did not answer at {url}. The files are cleaned \
                 directly. Active downloads are not stopped, so stop the \
                 daemon first for a full clean."
            );
            clean_cache_on_disk(scope.api_scope())
        }
    }
}

/// Clean the cache files directly from disk. The current track from
/// the saved playback state is kept when the state names one.
fn clean_cache_on_disk(scope: CacheScope) -> std::io::Result<()> {
    let paths = Paths::discover()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::NotFound, error.to_string()))?;
    paths.ensure()?;
    let keep = PersistedState::load(&paths.state_file())
        .ok()
        .and_then(|state| {
            state
                .current
                .and_then(|index| state.tracks.get(index))
                .map(|track| track.key())
        });
    let cache = CacheService::new(paths.cache_dir.join("downloads"), paths.covers_dir());
    let result = cache.clean(scope, keep.as_ref());
    print_clean_result(&result);
    Ok(())
}

/// Print the freed bytes and deleted file counts.
fn print_clean_result(result: &CacheCleanResult) {
    println!(
        "Cache cleaned: freed {} ({} {}, {} {}).",
        format_bytes(result.freed_bytes),
        result.downloads_deleted_files,
        plural(result.downloads_deleted_files, "download file"),
        result.covers_deleted_files,
        plural(result.covers_deleted_files, "cover file"),
    );
}

/// The singular or plural form of a file count noun.
fn plural(count: u64, singular: &str) -> String {
    if count == 1 {
        singular.to_string()
    } else {
        format!("{singular}s")
    }
}

/// Format a byte count for display.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn run_serve(
    bind: Option<String>,
    port: Option<u16>,
    headers: Option<PathBuf>,
    config: Option<PathBuf>,
) -> std::io::Result<()> {
    init_logging();

    let paths = Paths::discover()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::NotFound, error.to_string()))?;
    paths.ensure()?;

    let config_path = config.clone().unwrap_or_else(|| paths.config_file());
    let mut config = match config {
        Some(path) => DaemonConfig::load(&path),
        None => DaemonConfig::load_or_default(&config_path),
    }
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()))?;
    if let Some(value) = std::env::var("RECVRD_PODVERSE_URL")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_PODVERSE_URL").ok())
    {
        config.podverse.base_url = Some(value);
    }
    if let Some(value) = std::env::var("RECVRD_PODVERSE_TOKEN")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_PODVERSE_TOKEN").ok())
    {
        config.podverse.token = Some(value);
    }
    if let Some(value) = std::env::var("RECVRD_PODVERSE_SYNC")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_PODVERSE_SYNC").ok())
    {
        config.podverse.sync = value.eq_ignore_ascii_case("true") || value == "1";
    }
    if let Some(value) = std::env::var("RECVRD_LASTFM_ENABLED")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LASTFM_ENABLED").ok())
    {
        config.lastfm.enabled = value.eq_ignore_ascii_case("true") || value == "1";
    }
    if let Some(value) = std::env::var("RECVRD_LASTFM_API_KEY")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LASTFM_API_KEY").ok())
    {
        config.lastfm.api_key = Some(value);
    }
    if let Some(value) = std::env::var("RECVRD_LASTFM_API_SECRET")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LASTFM_API_SECRET").ok())
    {
        config.lastfm.api_secret = Some(value);
    }
    if let Some(value) = std::env::var("RECVRD_LASTFM_SESSION_KEY")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LASTFM_SESSION_KEY").ok())
    {
        config.lastfm.session_key = Some(value);
    }
    if let Some(value) = std::env::var("RECVRD_LISTENBRAINZ_ENABLED")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LISTENBRAINZ_ENABLED").ok())
    {
        config.listenbrainz.enabled = value.eq_ignore_ascii_case("true") || value == "1";
    }
    if let Some(value) = std::env::var("RECVRD_LISTENBRAINZ_TOKEN")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LISTENBRAINZ_TOKEN").ok())
    {
        config.listenbrainz.token = Some(value);
    }
    if let Some(value) = std::env::var("RECVRD_LOCAL_DIR")
        .ok()
        .or_else(|| std::env::var("YTERMUSICD_LOCAL_DIR").ok())
    {
        config.local.music_dir = Some(PathBuf::from(value));
    }
    if let Ok(value) = std::env::var("RECVRD_TIDAL_CLIENT_ID") {
        config.tidal.client_id = Some(value);
    }
    if let Ok(value) = std::env::var("RECVRD_TIDAL_CLIENT_SECRET") {
        config.tidal.client_secret = Some(value);
    }
    if let Ok(value) = std::env::var("RECVRD_TIDAL_QUALITY") {
        match recvrd_core::TidalQuality::parse(&value) {
            Some(quality) => config.tidal.quality = quality,
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("RECVRD_TIDAL_QUALITY must be LOW, HIGH or LOSSLESS, not {value:?}"),
                ));
            }
        }
    }
    // One credential without the other is a config error. The
    // daemon stops here, before any provider starts.
    {
        let has_id = config
            .tidal
            .client_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let has_secret = config
            .tidal
            .client_secret
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        if has_id != has_secret {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "tidal.client_id and tidal.client_secret must both be set",
            ));
        }
    }

    let bind = bind
        .or(config.bind)
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = port.or(config.port).unwrap_or(8080);
    let headers = headers.or(config.headers);

    let (auth_status, auth, auth_source) = match resolve_auth(&paths, headers.as_deref()) {
        Ok(loaded) => {
            log::info!("loaded auth from {}", loaded.source.display());
            if loaded.legacy {
                log::warn!(
                    "legacy headers path in use; move it to {}",
                    paths.headers_file().display()
                );
            }
            let source = loaded.source.clone();
            (
                AuthStatus::ok(loaded.source),
                Some(loaded.auth),
                Some(source),
            )
        }
        Err(error) => {
            log::error!("{error}");
            eprintln!("{error}");
            eprintln!(
                "Create a headers.txt with `Cookie:` and `User-Agent:` lines, \
                 or pass `--headers <path>`. See README.md#authentication."
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                error.to_string(),
            ));
        }
    };

    let dbus = config.dbus;
    let parallel_downloads = config.parallel_downloads;
    let cover_cache_bytes = config.cover_cache_mb.saturating_mul(1024 * 1024);
    let cache_limit_bytes = config.cache_limit_mb.saturating_mul(1024 * 1024);
    let downloader = match config.downloader {
        ConfigDownloader::Ytdlp => YoutubeDownloader::new(),
        ConfigDownloader::RustyYtdl => {
            log::warn!("rusty-ytdl backend requested but not compiled; using yt-dlp");
            YoutubeDownloader::new()
        }
    };
    let cache_dir = paths.cache_dir.clone();
    let covers_dir = paths.covers_dir();
    let state_path = paths.state_file();
    if let Err(error) = migrate_cache(&cache_dir, &covers_dir) {
        log::error!("cache migration failed: {error}");
        eprintln!("cache migration failed: {error}");
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
    }
    log::info!("starting recvrd serve on {bind}:{port}");
    if !is_loopback_bind(&bind) {
        let warning = format!(
            "WARNING: bind address {bind} is not loopback. The daemon API has no \
             authentication, so any host that can reach {bind}:{port} can control playback \
             and playlists. Bind 127.0.0.1 and use a reverse proxy for remote access."
        );
        log::warn!("{warning}");
        eprintln!("{warning}");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let settings = Arc::new(PlaybackSettingsStore::load(paths.settings_file()));
        let offline = Arc::new(AtomicBool::new(settings.offline()));

        let rss = Arc::new(RssProvider::new(paths.rss_feeds_file()));
        let local_playlists = Arc::new(LocalPlaylistStore::new(paths.local_playlists_file()));
        if offline.load(Ordering::SeqCst) {
            log::info!("offline mode is on; skipping the RSS refresh");
        } else {
            for (id, result) in rss.refresh_all().await {
                match result {
                    Ok(feed) => log::info!(
                        "refreshed RSS feed {} ({} episodes)",
                        feed.title,
                        feed.episode_count
                    ),
                    Err(error) => log::warn!("could not refresh RSS feed {id}: {error}"),
                }
            }
        }

        let podverse = match config.podverse.base_url.as_deref() {
            Some(base_url) => match PodverseProvider::new(&config.podverse) {
                Ok(provider) => {
                    log::info!("Podverse provider ready for {base_url}");
                    Some(Arc::new(provider))
                }
                Err(error) => {
                    log::error!("Podverse provider disabled: {error}");
                    None
                }
            },
            None => None,
        };
        let local = config.local.music_dir.as_ref().map(|dir| {
            log::info!("local files provider ready for {}", dir.display());
            Arc::new(LocalProvider::new(dir))
        });
        // The TIDAL provider starts only with user credentials.
        // Construction reads the saved session and makes no
        // network call.
        let tidal = if config.tidal.is_configured() {
            match TidalProvider::new(&config.tidal, paths.tidal_session_file()) {
                Ok(provider) => {
                    log::info!("TIDAL provider ready");
                    Some(Arc::new(provider))
                }
                Err(error) => {
                    log::error!("TIDAL provider disabled: {error}");
                    None
                }
            }
        } else {
            None
        };
        if let Some(tidal) = &tidal
            && offline.load(Ordering::SeqCst)
            && let Err(error) = tidal.set_offline(true).await
        {
            log::warn!("could not start TIDAL in offline mode: {error}");
        }
        let mut providers = Vec::new();
        if local.is_some() {
            providers.push(ProviderId::Local);
        }
        providers.push(ProviderId::Rss);
        if podverse.is_some() {
            providers.push(ProviderId::Podverse);
        }
        providers.push(ProviderId::Youtube);
        if tidal.is_some() {
            providers.push(ProviderId::Tidal);
        }

        let music = Arc::new(ReloadableMusicApi::new(
            auth,
            auth_source.as_ref().map(|path| path.display().to_string()),
            rss.clone(),
            podverse.clone(),
            local.clone(),
            tidal.clone(),
            offline.clone(),
        ));
        if !offline.load(Ordering::SeqCst)
            && let Err(error) = music.connect_now().await
        {
            log::error!("could not create YouTube Music client: {error}");
        }
        let music: Arc<dyn MusicApi> = music;

        let sink = RodioSink::spawn(
            config.initial_volume,
            config.audio.sample_rate,
            config.audio.format,
        );
        let playback = Arc::new(AsyncMutex::new(PlaybackService::with_streams(
            sink,
            cache_dir.clone(),
            config.initial_volume,
            settings.clone(),
            Arc::new(HttpStreamFactory),
        )));
        {
            let mut service = playback.lock().await;
            service.set_source_resolver(Arc::new(CompositeSourceResolver::new(tidal.clone())));
            if settings.offline()
                && let Err(error) = service.set_offline(true).await
            {
                log::warn!("could not start in offline mode: {error:?}");
            }
            match service.load_state(&state_path) {
                Ok(()) => log::info!("restored playback state from {}", state_path.display()),
                Err(error) => {
                    log::warn!(
                        "could not restore {}: {error}; starting with empty state",
                        state_path.display()
                    );
                    let backup = state_path.with_extension("json.bad");
                    let _ = std::fs::rename(&state_path, backup);
                }
            }
            service.set_history_path(&paths.history_file());
            service.set_wait_for_downloads(true);
        }

        // Start Podverse position sync when the config enables it.
        // The worker reads the remote position of the restored
        // current track, so a restart resumes where another device
        // left off.
        if let Some(sender) =
            podverse_sync::start_sync(&config.podverse, playback.clone(), offline.clone())
        {
            log::info!("Podverse position sync is on");
            let startup_read = {
                let mut service = playback.lock().await;
                service.set_position_sync(sender.clone());
                service.snapshot().current.map(|track| {
                    let feed_url = track
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.feed_url.clone());
                    let enclosure_url = track.source.as_ref().map(|source| source.url.clone());
                    recvrd_core::PositionSyncEvent::Read {
                        key: track.key(),
                        feed_url,
                        enclosure_url,
                    }
                })
            };
            if let Some(event) = startup_read {
                let _ = sender.try_send(event);
            }
        } else if config.podverse.sync {
            log::warn!("Podverse position sync is on, but no base URL or token is set");
        }

        // Start the scrobblers. They share one event stream, and the
        // daemon creates nothing while both services are off.
        if config.lastfm.enabled || config.listenbrainz.enabled {
            let (scrobble_tx, _) = tokio::sync::broadcast::channel(64);
            let lastfm_on = lastfm::start(&config.lastfm, offline.clone(), scrobble_tx.subscribe());
            let listenbrainz_on = listenbrainz::start(
                &config.listenbrainz,
                offline.clone(),
                scrobble_tx.subscribe(),
            );
            if lastfm_on || listenbrainz_on {
                let mut service = playback.lock().await;
                service.set_scrobble_sender(scrobble_tx);
            }
        }

        let downloads = Arc::new(DownloadService::new(
            cache_dir,
            parallel_downloads,
            Arc::new(CompositeDownloader::new(
                Arc::new(downloader),
                rss.clone(),
                podverse.clone(),
                tidal.clone(),
            )),
        ));
        let cache = Arc::new(CacheService::new(
            paths.cache_dir.join("downloads"),
            covers_dir.clone(),
        ));
        {
            let keep = {
                let playback = playback.lock().await;
                cache_keep_keys(&playback.queue_snapshot())
            };
            let eviction = cache.enforce_limit(cache_limit_bytes, &keep);
            if eviction.freed_bytes > 0 {
                log::info!(
                    "cache limit evicted {} files ({} bytes)",
                    eviction.deleted_files,
                    eviction.freed_bytes
                );
            }
        }
        let backfill_cache = cache.clone();
        let durations = tokio::task::spawn_blocking(move || backfill_cache.backfill_durations())
            .await
            .unwrap_or_default();
        if !durations.is_empty() {
            let mut service = playback.lock().await;
            if service.fill_missing_durations(&durations)
                && let Err(error) = service.save_state(&state_path)
            {
                log::warn!("could not save playback state: {error}");
            }
        }
        downloads.spawn(playback.clone(), cache.clone(), cache_limit_bytes);
        let restored_tracks: Vec<recvrd_core::Track> = if offline.load(Ordering::SeqCst) {
            Vec::new()
        } else {
            playback
                .lock()
                .await
                .queue_snapshot()
                .items
                .into_iter()
                .map(|item| item.track)
                .filter(|track| settings.mode(track.provider) != PlaybackMode::Stream)
                .filter(|track| track.provider != ProviderId::Local)
                .collect()
        };
        if !restored_tracks.is_empty() {
            downloads.queue_playlist(&restored_tracks);
        }
        let downloads_control: Arc<dyn DownloadControl> = downloads.clone();
        let artwork = Arc::new(ArtworkCache::with_offline(
            covers_dir.clone(),
            cover_cache_bytes,
            Arc::new(CompositeCoverFetcher::new(
                Arc::new(YoutubeCoverFetcher::new()),
                rss.clone(),
                podverse,
                local,
                tidal.clone(),
            )),
            offline.clone(),
        ));

        let (commands, mut command_rx) = mpsc::unbounded_channel();
        let command_playback = playback.clone();
        let command_state_path = state_path.clone();
        tokio::spawn(async move {
            while let Some(command) = command_rx.recv().await {
                let mut service = command_playback.lock().await;
                if let Err(error) = service.handle_command(command).await {
                    log::warn!("playback command failed: {error:?}");
                }
                if let Err(error) = service.save_state(&command_state_path) {
                    log::warn!("could not save playback state: {error}");
                }
            }
        });

        let tick_playback = playback.clone();
        let tick_state_path = state_path.clone();
        let tick_downloads = downloads.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            let mut ticks = 0u32;
            let mut queued_pending: Option<TrackKey> = None;
            loop {
                interval.tick().await;
                let pending = {
                    let mut service = tick_playback.lock().await;
                    if let Err(error) = service.tick().await {
                        log::warn!("playback tick failed: {error:?}");
                    }
                    ticks = ticks.wrapping_add(1);
                    if ticks.is_multiple_of(10)
                        && let Err(error) = service.save_state(&tick_state_path)
                    {
                        log::warn!("could not save playback state: {error}");
                    }
                    service.pending_download_track()
                };
                let pending_key = pending.as_ref().map(|track| track.key());
                if let Some(track) = pending
                    && pending_key != queued_pending
                {
                    tick_downloads.queue_tracks(std::slice::from_ref(&track));
                    queued_pending = pending_key;
                } else if pending_key.is_none() {
                    queued_pending = None;
                }
            }
        });

        let serve_playback = playback.clone();
        let result = server::serve(
            &bind,
            port,
            auth_status,
            music,
            serve_playback,
            downloads_control,
            artwork,
            cache,
            commands,
            dbus,
            rss,
            tidal,
            local_playlists,
            providers,
            settings,
        )
        .await;
        if let Err(error) = playback.lock().await.save_state(&state_path) {
            log::warn!("could not save playback state on shutdown: {error}");
        }
        result
    })
}

/// The track keys the cache eviction pass must keep: every track in
/// the current queue.
fn cache_keep_keys(snapshot: &recvrd_core::QueueSnapshot) -> Vec<TrackKey> {
    snapshot.items.iter().map(|item| item.track.key()).collect()
}

/// Move a version 0 cache into the provider-scoped layout, and
/// upgrade the database to version 1. Flat download and cover files
/// move to `downloads/youtube/` and `covers/youtube/`. A file that
/// cannot move stays in place and is logged, so a bad cache never
/// blocks startup. A database with an unknown version is an error.
fn migrate_cache(cache_dir: &Path, covers_dir: &Path) -> Result<(), String> {
    let database = database::YTLocalDatabase::new(cache_dir.to_path_buf());
    database.upgrade().map_err(|error| error.to_string())?;
    migrate_flat_files(
        &cache_dir.join("downloads"),
        &["mp4", "json", "part"],
        cache_dir,
    );
    migrate_flat_files(covers_dir, &["jpg"], cache_dir);
    Ok(())
}

/// Move flat files in `dir` into the `youtube` subdirectory. Files
/// with an invalid id go to quarantine, not to the trash.
fn migrate_flat_files(dir: &Path, extensions: &[&str], cache_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let scoped = dir.join(ProviderId::Youtube.as_str());
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
            continue;
        };
        if !extensions.contains(&extension) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if !ProviderId::Youtube.validate_id(stem) {
            quarantine(&path, cache_dir);
            continue;
        }
        if std::fs::create_dir_all(&scoped).is_err() {
            log::warn!("could not create {}", scoped.display());
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        move_or_quarantine(&path, &scoped.join(name), cache_dir);
    }
}

/// Move `source` to `target`. When `target` exists, keep the larger
/// file and quarantine the smaller one.
fn move_or_quarantine(source: &Path, target: &Path, cache_dir: &Path) {
    if !target.exists() {
        if let Err(error) = std::fs::rename(source, target) {
            log::warn!(
                "could not move {} to {}: {error}",
                source.display(),
                target.display()
            );
        }
        return;
    }
    let source_len = std::fs::metadata(source)
        .map(|data| data.len())
        .unwrap_or(0);
    let target_len = std::fs::metadata(target)
        .map(|data| data.len())
        .unwrap_or(0);
    if source_len > target_len {
        quarantine(target, cache_dir);
        if let Err(error) = std::fs::rename(source, target) {
            log::warn!(
                "could not move {} to {}: {error}",
                source.display(),
                target.display()
            );
        }
    } else {
        quarantine(source, cache_dir);
    }
}

/// Move `path` to `cache/quarantine/`. A name clash adds a number.
fn quarantine(path: &Path, cache_dir: &Path) {
    let dir = cache_dir.join("quarantine");
    if std::fs::create_dir_all(&dir).is_err() {
        log::warn!("could not create {}", dir.display());
        return;
    }
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return;
    };
    let mut target = dir.join(name);
    let mut suffix = 1;
    while target.exists() {
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("file");
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        target = dir.join(format!("{stem}-{suffix}.{extension}"));
        suffix += 1;
    }
    if let Err(error) = std::fs::rename(path, &target) {
        log::warn!("could not quarantine {}: {error}", path.display());
    }
}

fn init_logging() {
    // The stream downloader and tidalrs log signed URLs and API bodies.
    let _ = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,stream_download=off,tidalrs=error"),
    )
    .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn write_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn cache_keep_keys_includes_every_queue_track() {
        let track = |id: &str| recvrd_core::Track {
            provider: ProviderId::Youtube,
            track_id: id.to_string(),
            ..Default::default()
        };
        let snapshot = recvrd_core::QueueSnapshot {
            items: vec![
                recvrd_core::QueueItem {
                    track: track("abcdefghijk"),
                    download: common_structs::MusicDownloadStatus::NotDownloaded,
                },
                recvrd_core::QueueItem {
                    track: track("zyxwvutsrqp"),
                    download: common_structs::MusicDownloadStatus::NotDownloaded,
                },
            ],
            current: Some(0),
            ..Default::default()
        };

        assert_eq!(
            cache_keep_keys(&snapshot),
            vec![
                TrackKey::youtube("abcdefghijk"),
                TrackKey::youtube("zyxwvutsrqp"),
            ]
        );
    }

    #[test]
    fn migrate_cache_moves_flat_files_into_the_youtube_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let covers = cache.join("covers");
        write_file(&cache.join("downloads/abcdefghijk.mp4"), b"video");
        write_file(&cache.join("downloads/abcdefghijk.json"), b"{}");
        write_file(&cache.join("downloads/abcdefghijk.part"), b"part");
        write_file(&covers.join("abcdefghijk.jpg"), b"jpeg");
        write_file(&cache.join("downloads/notes.txt"), b"keep me");

        migrate_cache(cache, &covers).unwrap();

        assert!(cache.join("downloads/youtube/abcdefghijk.mp4").exists());
        assert!(cache.join("downloads/youtube/abcdefghijk.json").exists());
        assert!(cache.join("downloads/youtube/abcdefghijk.part").exists());
        assert!(covers.join("youtube/abcdefghijk.jpg").exists());
        assert!(cache.join("downloads/notes.txt").exists());
        assert!(!cache.join("quarantine").exists());
    }

    #[test]
    fn migrate_cache_quarantines_files_with_invalid_ids() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let covers = cache.join("covers");
        write_file(&cache.join("downloads/short.mp4"), b"video");
        write_file(&covers.join("not-an-id.jpg"), b"jpeg");

        migrate_cache(cache, &covers).unwrap();

        assert!(cache.join("quarantine/short.mp4").exists());
        assert!(cache.join("quarantine/not-an-id.jpg").exists());
        assert!(!cache.join("downloads/youtube").exists());
        assert!(!covers.join("youtube").exists());
    }

    #[test]
    fn migrate_cache_keeps_the_larger_file_on_collision() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let covers = cache.join("covers");
        // Flat file is smaller than the scoped copy: flat is quarantined.
        write_file(&cache.join("downloads/abcdefghijk.mp4"), b"small");
        write_file(
            &cache.join("downloads/youtube/abcdefghijk.mp4"),
            b"much larger scoped copy",
        );
        // Flat file is larger than the scoped copy: scoped is quarantined.
        write_file(
            &cache.join("downloads/zzzzzzzzzzz.mp4"),
            b"much larger flat copy",
        );
        write_file(&cache.join("downloads/youtube/zzzzzzzzzzz.mp4"), b"small");

        migrate_cache(cache, &covers).unwrap();

        assert_eq!(
            std::fs::read(cache.join("downloads/youtube/abcdefghijk.mp4")).unwrap(),
            b"much larger scoped copy"
        );
        assert!(cache.join("quarantine/abcdefghijk.mp4").exists());
        assert_eq!(
            std::fs::read(cache.join("downloads/youtube/zzzzzzzzzzz.mp4")).unwrap(),
            b"much larger flat copy"
        );
        assert!(cache.join("quarantine/zzzzzzzzzzz.mp4").exists());
    }

    #[test]
    fn migrate_cache_rejects_an_unknown_database_version() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        let covers = cache.join("covers");
        write_file(&cache.join("db.bin"), b"YTDB\x63");

        let error = migrate_cache(cache, &covers).unwrap_err();
        assert!(error.contains("unsupported database version 99"), "{error}");
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_serve() {
        let cli = Cli::try_parse_from(["recvrd", "serve"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Serve {
                bind: None,
                port: None,
                headers: None,
                config: None
            }
        ));
    }

    #[test]
    fn parses_serve_options() {
        let cli = Cli::try_parse_from([
            "recvrd",
            "serve",
            "--bind",
            "0.0.0.0",
            "--port",
            "9000",
            "--headers",
            "/tmp/headers.txt",
            "--config",
            "/tmp/config.toml",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Serve {
                bind: Some(bind),
                port: Some(9000),
                headers: Some(headers),
                config: Some(config),
            } if bind == "0.0.0.0"
                && headers.as_path() == std::path::Path::new("/tmp/headers.txt")
                && config.as_path() == std::path::Path::new("/tmp/config.toml")
        ));
    }

    #[test]
    fn parses_mcp() {
        let cli = Cli::try_parse_from(["recvrd", "mcp"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Mcp {
                url: None,
                debug: false
            }
        ));
    }

    #[test]
    fn parses_mcp_url() {
        let cli = Cli::try_parse_from(["recvrd", "mcp", "--url", "http://127.0.0.1:9000"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Mcp { url: Some(url), .. } if url == "http://127.0.0.1:9000"
        ));
    }

    #[test]
    fn parses_mcp_debug() {
        let cli = Cli::try_parse_from(["recvrd", "mcp", "--debug"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Mcp {
                url: None,
                debug: true
            }
        ));
    }

    #[test]
    fn rejects_unknown_subcommand() {
        assert!(Cli::try_parse_from(["recvrd", "wat"]).is_err());
    }

    #[test]
    fn parses_cache_clean() {
        let cli = Cli::try_parse_from(["recvrd", "cache", "clean"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Cache {
                command: CacheCommand::Clean {
                    scope: CliCacheScope::All,
                    url: None
                }
            }
        ));
    }

    #[test]
    fn parses_cache_clean_scope_and_url() {
        let cli = Cli::try_parse_from([
            "recvrd",
            "cache",
            "clean",
            "--scope",
            "downloads",
            "--url",
            "http://127.0.0.1:9000",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Cache {
                command: CacheCommand::Clean {
                    scope: CliCacheScope::Downloads,
                    url: Some(url),
                }
            } if url == "http://127.0.0.1:9000"
        ));
    }

    #[test]
    fn rejects_cache_without_subcommand() {
        assert!(Cli::try_parse_from(["recvrd", "cache"]).is_err());
    }

    #[test]
    fn rejects_unknown_cache_scope() {
        assert!(Cli::try_parse_from(["recvrd", "cache", "clean", "--scope", "music"]).is_err());
    }

    #[test]
    fn cache_scope_maps_to_api_scope() {
        assert_eq!(CliCacheScope::Downloads.api_scope(), CacheScope::Downloads);
        assert_eq!(CliCacheScope::Covers.api_scope(), CacheScope::Covers);
        assert_eq!(CliCacheScope::All.api_scope(), CacheScope::All);
    }

    #[test]
    fn format_bytes_uses_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MiB");
    }

    #[test]
    fn legacy_environment_fills_a_missing_new_name() {
        let updates = legacy_env_updates(|name| match name {
            "YTERMUSICD_URL" => Some("http://old".into()),
            _ => None,
        });
        assert_eq!(updates, vec![("RECVRD_URL", "http://old".into())]);
    }

    #[test]
    fn legacy_environment_does_not_replace_a_new_name() {
        let updates = legacy_env_updates(|name| match name {
            "RECVRD_URL" => Some("http://new".into()),
            "YTERMUSICD_URL" => Some("http://old".into()),
            _ => None,
        });
        assert!(
            updates.iter().all(|(name, _)| *name != "RECVRD_URL"),
            "{updates:?}"
        );
    }
}
