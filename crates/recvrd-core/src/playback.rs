use crate::{
    events::{CoreEvent, EventBus, Snapshot},
    history::{HISTORY_MIN_PLAY_SECS, History, HistoryEntry, now_unix},
    model::{AudioOutput, PlaybackSnapshot, PlaybackStatus, Queue, RepeatMode, Track},
    settings::PlaybackSettingsStore,
    state::{PersistedState, STATE_VERSION, StateError, TrackPositions},
};
use async_trait::async_trait;
use common_structs::{
    PlaybackMode, PlaybackSourceKind, ProviderId, ReadSeek, TrackKey, TrackSource,
    format_duration_secs,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc};

/// Delay before the playback service retries a track after a failed restart.
const STREAM_RESTART_RETRY: Duration = Duration::from_secs(5);
/// Longest delay between playback restart attempts.
const STREAM_RESTART_MAX_DELAY: Duration = Duration::from_secs(60);
/// A restored position within this margin of the end of the track
/// counts as the end. Resume starts from zero instead.
const RESUME_END_MARGIN: Duration = Duration::from_secs(5);
/// A remote position applies to playback only within this window
/// after the track starts. A late read only updates the map.
const REMOTE_APPLY_WINDOW: Duration = Duration::from_secs(10);
/// Tolerance for clock skew between the daemon and the Podverse
/// server, in seconds, when it compares write times.
const REMOTE_TIMESTAMP_TOLERANCE_SECS: u64 = 5;
/// A play scrobbles after this many seconds, or after half the
/// track, whichever comes first.
const SCROBBLE_MIN_SECS: Duration = Duration::from_secs(240);
/// Maximum in-memory cleared positions. The map only breaks ties
/// between a local clear and an old remote row.
const MAX_CLEARED_POSITIONS: usize = 1000;

/// A play in progress: the track, when it started, and the
/// position it started from. The history records the play when it
/// ends.
struct CurrentPlay {
    track: Track,
    started_at: u64,
    start_position: Duration,
}

/// A stream reader that the daemon opens before it starts playback.
pub struct StreamReader {
    /// The blocking reader for the audio decoder.
    pub reader: Box<dyn ReadSeek + Send + Sync>,
    /// The MIME type of the stream.
    pub mime: Option<String>,
    /// The byte length of the stream.
    pub length: Option<u64>,
    /// Whether the stream supports seek requests.
    pub seekable: bool,
}

/// The media that the audio sink must play.
pub enum PlaybackSource {
    /// A local cache file.
    File(PathBuf),
    /// A remote stream with an open reader.
    Stream(StreamReader),
}

/// Opens a remote stream without blocking the audio thread.
#[async_trait]
#[allow(clippy::double_must_use)]
pub trait StreamFactory: Send + Sync {
    /// Open a reader for a track source.
    async fn open(&self, source: &TrackSource) -> Result<StreamReader, String>;
}

/// Resolves a fresh stream source for a track at play time.
/// Providers with expiring stream URLs implement this trait. The
/// track itself carries no source, so queue state and local
/// playlists never hold a signed URL.
#[async_trait]
#[allow(clippy::double_must_use)]
pub trait SourceResolver: Send + Sync {
    /// Return a fresh source for the track. `None` means the
    /// resolver does not own the track. The stored source applies.
    async fn resolve(&self, track: &Track) -> Result<Option<TrackSource>, String>;
}

/// A source resolver that owns no track.
pub struct NoSourceResolver;

#[async_trait]
impl SourceResolver for NoSourceResolver {
    async fn resolve(&self, _track: &Track) -> Result<Option<TrackSource>, String> {
        Ok(None)
    }
}

/// A stream factory for tests and clients without streaming support.
pub struct NoStreamFactory;

#[async_trait]
impl StreamFactory for NoStreamFactory {
    async fn open(&self, _source: &TrackSource) -> Result<StreamReader, String> {
        Err("streaming is not available".to_string())
    }
}

/// Abstraction over the audio backend so playback can be tested without a
/// device, and swapped for a real implementation in the daemon.
pub trait AudioSink {
    type Error: std::error::Error + Send + Sync + 'static;

    fn play(&mut self, track: &Track, source: PlaybackSource) -> Result<(), Self::Error>;
    fn pause(&mut self) -> Result<(), Self::Error>;
    fn resume(&mut self) -> Result<(), Self::Error>;
    fn stop(&mut self) -> Result<(), Self::Error>;
    fn seek(&mut self, position: Duration) -> Result<(), Self::Error>;
    fn set_volume(&mut self, volume: u8) -> Result<(), Self::Error>;
    /// Silence or restore the output without changing the logical volume.
    fn set_output_muted(&mut self, muted: bool) -> Result<(), Self::Error> {
        let _ = muted;
        Ok(())
    }
    /// Total length of the loaded media, when the sink knows it.
    fn duration(&self) -> Option<Duration> {
        None
    }
    /// Whether the current track has finished. Real sinks should implement
    /// this; test sinks can leave the default.
    fn is_finished(&self) -> bool {
        false
    }

    /// Return and clear the flag that reports a failed output stream.
    ///
    /// The playback service uses this flag to restart the current track
    /// after the sink rebuilds its output.
    fn take_stream_error(&mut self) -> bool {
        false
    }

    /// The last known playback position of the sink, when it knows it.
    fn position(&self) -> Option<Duration> {
        None
    }

    /// The output sample rate and format, when the sink reports them.
    fn output_format(&self) -> Option<AudioOutput> {
        None
    }
}

/// Commands accepted by the playback service from HTTP, MPRIS and MCP.
#[derive(Debug, Clone)]
pub enum PlaybackCommand {
    PlayPlaylist(Vec<Track>),
    PlayTrack(Track),
    Enqueue(Track),
    Remove(usize),
    MoveItem { from: usize, to: usize },
    Clear,
    Stop,
    PlayIndex(usize),
    Pause,
    Resume,
    Toggle,
    Next,
    Previous,
    Seek(Duration),
    SeekBy(f64),
    SetVolume(u8),
    SetShuffle(bool),
    SetRepeat(RepeatMode),
    SetOffline(bool),
}

#[derive(Debug, Error)]
pub enum PlaybackError {
    #[error("audio sink error: {0}")]
    Sink(String),
    #[error("no current track")]
    NoCurrentTrack,
    #[error("queue index out of bounds")]
    IndexOutOfBounds,
    #[error("invalid seek position")]
    InvalidPosition,
    #[error("unsupported playback mode: {0}")]
    UnsupportedMode(String),
    #[error("track is not available offline")]
    NotCached,
    #[error("unknown media format: {0}")]
    UnknownFormat(String),
}

/// A position sync request for the Podverse queue worker. The
/// playback service emits these events. The worker sends them to
/// the API. The worker never blocks playback.
#[derive(Debug, Clone)]
pub enum PositionSyncEvent {
    /// A position was recorded for a track. Push it to now-playing.
    Write {
        key: TrackKey,
        position: Duration,
        duration: Option<Duration>,
        completed: bool,
        feed_url: Option<String>,
        enclosure_url: Option<String>,
    },
    /// A track finished. Move it to history.
    Finished {
        key: TrackKey,
        duration: Option<Duration>,
        feed_url: Option<String>,
        enclosure_url: Option<String>,
    },
    /// A track started. Read the remote position for it.
    Read {
        key: TrackKey,
        feed_url: Option<String>,
        enclosure_url: Option<String>,
    },
}

impl PositionSyncEvent {
    /// The track this event concerns.
    pub fn key(&self) -> &TrackKey {
        match self {
            Self::Write { key, .. } | Self::Finished { key, .. } | Self::Read { key, .. } => key,
        }
    }
}

/// A play event for the Last.fm worker.
#[derive(Debug, Clone)]
pub enum ScrobbleEvent {
    /// A music track started. Send a now-playing update.
    NowPlaying { track: Track, started_at: u64 },
    /// A music track reached the scrobble threshold. Send a scrobble.
    Scrobble { track: Track, started_at: u64 },
}

/// Headless playback service. Owns the queue, playback state and event bus.
pub struct PlaybackService<S: AudioSink> {
    queue: Queue,
    status: PlaybackStatus,
    position: Duration,
    started_at: Option<Instant>,
    volume: u8,
    /// Silence the audio sink without changing the logical volume.
    output_muted: bool,
    sink: S,
    cache_dir: PathBuf,
    events: EventBus,
    wait_for_downloads: bool,
    pending_start: bool,
    /// Position saved by a format switch that did not start playback.
    /// The next play command starts the new source at this position.
    reload_on_resume: Option<Duration>,
    /// Source that the paused sink still holds. A format switch back to
    /// this source can seek and resume without reopening the stream.
    sink_source: Option<(TrackSource, PlaybackSourceKind)>,
    offline: bool,
    settings: Arc<PlaybackSettingsStore>,
    streams: Arc<dyn StreamFactory>,
    resolver: Arc<dyn SourceResolver>,
    source_kind: Option<PlaybackSourceKind>,
    restart_pending: Option<Duration>,
    /// Saved position to resume at on the first start after a
    /// restore. A tick never consumes this position: the daemon
    /// stays stopped until the user presses play.
    resume_pending: Option<Duration>,
    /// The track that `resume_pending` belongs to.
    resume_track: Option<TrackKey>,
    /// Saved positions for tracks in the queue.
    positions: TrackPositions,
    /// Write times of positions that local playback cleared. The
    /// map is memory only. It lets the remote-adopt rule tell a
    /// local rewind apart from a track that never played.
    positions_cleared: HashMap<String, u64>,
    /// Channel for position sync events, when the daemon runs one.
    sync_tx: Option<mpsc::Sender<PositionSyncEvent>>,
    /// Channel for Last.fm events, when the daemon runs a scrobbler.
    scrobble_tx: Option<broadcast::Sender<ScrobbleEvent>>,
    /// True when the current play already sent a scrobble.
    scrobbled: bool,
    restart_at: Option<Instant>,
    restart_delay: Duration,
    /// Listen history, newest first.
    history: History,
    /// History file. The daemon sets this at startup; without it
    /// the history stays in memory.
    history_path: Option<PathBuf>,
    /// The play in progress, if any.
    current_play: Option<CurrentPlay>,
    /// The output sample rate and format, when the sink reports them.
    audio: Option<AudioOutput>,
}

impl<S: AudioSink> PlaybackService<S> {
    pub fn new(sink: S, cache_dir: impl Into<PathBuf>, initial_volume: u8) -> Self {
        Self::with_streams(
            sink,
            cache_dir,
            initial_volume,
            Arc::new(PlaybackSettingsStore::new(
                PathBuf::new(),
                crate::settings::PlaybackSettings::default(),
            )),
            Arc::new(NoStreamFactory),
        )
    }

    pub fn with_streams(
        sink: S,
        cache_dir: impl Into<PathBuf>,
        initial_volume: u8,
        settings: Arc<PlaybackSettingsStore>,
        streams: Arc<dyn StreamFactory>,
    ) -> Self {
        let queue = Queue::new();
        let events = EventBus::new(Snapshot {
            playback: PlaybackSnapshot::default(),
            queue: queue.snapshot(),
        });
        let audio = sink.output_format();
        Self {
            queue,
            status: PlaybackStatus::Stopped,
            position: Duration::ZERO,
            started_at: None,
            volume: initial_volume.min(100),
            output_muted: false,
            sink,
            cache_dir: cache_dir.into(),
            events,
            wait_for_downloads: false,
            pending_start: false,
            reload_on_resume: None,
            sink_source: None,
            offline: false,
            settings,
            streams,
            resolver: Arc::new(NoSourceResolver),
            source_kind: None,
            restart_pending: None,
            resume_pending: None,
            resume_track: None,
            positions: TrackPositions::default(),
            positions_cleared: HashMap::new(),
            sync_tx: None,
            scrobble_tx: None,
            scrobbled: false,
            restart_at: None,
            restart_delay: STREAM_RESTART_RETRY,
            history: History::new(),
            history_path: None,
            current_play: None,
            audio,
        }
    }

    /// The output sample rate and format, when the sink reports them.
    pub fn audio_output(&self) -> Option<AudioOutput> {
        self.audio
    }

    /// Attach the play-time source resolver. The daemon connects
    /// providers with expiring stream URLs here.
    pub fn set_source_resolver(&mut self, resolver: Arc<dyn SourceResolver>) {
        self.resolver = resolver;
    }

    /// Attach a channel for position sync events. The daemon
    /// connects the Podverse sync worker here.
    pub fn set_position_sync(&mut self, sender: mpsc::Sender<PositionSyncEvent>) {
        self.sync_tx = Some(sender);
    }

    /// Attach a channel for scrobble events. The daemon connects every
    /// enabled scrobbler to it.
    pub fn set_scrobble_sender(&mut self, sender: broadcast::Sender<ScrobbleEvent>) {
        self.scrobble_tx = Some(sender);
    }

    /// Return the saved position for a track, if the map holds one.
    pub fn saved_position(&self, key: &TrackKey) -> Option<Duration> {
        self.positions.get(key)
    }

    /// Send a position sync event. A full or closed channel drops
    /// the event. Sync never blocks playback.
    fn emit_sync(&self, event: PositionSyncEvent) {
        if let Some(sender) = &self.sync_tx {
            let _ = sender.try_send(event);
        }
    }

    /// Send a scrobble event. No receiver drops the event.
    /// Scrobbling never blocks playback.
    fn emit_scrobble(&self, event: ScrobbleEvent) {
        if let Some(sender) = &self.scrobble_tx {
            let _ = sender.send(event);
        }
    }

    /// Music tracks scrobble. RSS podcast episodes do not.
    fn scrobbles(track: &Track) -> bool {
        track.provider != common_structs::ProviderId::Rss
    }

    /// Emit a scrobble when the current play reaches the threshold.
    /// The threshold is half the track or four minutes, whichever
    /// comes first. One play emits at most one scrobble.
    fn maybe_scrobble(&mut self) {
        if self.scrobble_tx.is_none() || self.scrobbled {
            return;
        }
        let Some(play) = &self.current_play else {
            return;
        };
        if !Self::scrobbles(&play.track) {
            return;
        }
        let played = self.current_position().saturating_sub(play.start_position);
        let threshold = parse_duration(&play.track.duration)
            .map_or(SCROBBLE_MIN_SECS, |duration| {
                (duration / 2).min(SCROBBLE_MIN_SECS)
            });
        if played < threshold {
            return;
        }
        let event = ScrobbleEvent::Scrobble {
            track: play.track.clone(),
            started_at: play.started_at,
        };
        self.scrobbled = true;
        self.emit_scrobble(event);
    }

    /// Remember a local clear time and keep the map bounded.
    fn remember_cleared(&mut self, key: &TrackKey) {
        let key = key.to_string();
        if self.positions_cleared.len() >= MAX_CLEARED_POSITIONS
            && !self.positions_cleared.contains_key(&key)
            && let Some(oldest) = self
                .positions_cleared
                .iter()
                .min_by_key(|(_, updated_at)| **updated_at)
                .map(|(key, _)| key.clone())
        {
            self.positions_cleared.remove(&oldest);
        }
        self.positions_cleared.insert(key, now_secs());
    }

    /// The RSS identity fields for a track, for Podverse sync.
    fn sync_identity(track: &Track) -> (Option<String>, Option<String>) {
        (
            track
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.feed_url.clone()),
            track.source.as_ref().map(|source| source.url.clone()),
        )
    }

    /// Apply a remote position from the Podverse queue. The remote
    /// side wins only when its write is newer than the last local
    /// write for the track. A missing local entry counts as a write
    /// at time zero, unless local playback cleared the entry. When
    /// the remote write time is missing, adopt only if the local map
    /// has no entry and local playback did not clear one. The method
    /// returns true when it adopts the remote position.
    pub fn apply_remote_position(
        &mut self,
        key: &TrackKey,
        position: Duration,
        remote_updated_at: Option<u64>,
    ) -> bool {
        let local_updated_at = self
            .positions
            .updated_at(key)
            .or_else(|| self.positions_cleared.get(&key.to_string()).copied())
            .unwrap_or(0);
        let remote_is_newer = match remote_updated_at {
            Some(remote_updated_at) => {
                remote_updated_at > local_updated_at.saturating_add(REMOTE_TIMESTAMP_TOLERANCE_SECS)
            }
            None => {
                self.positions.get(key).is_none()
                    && !self.positions_cleared.contains_key(&key.to_string())
            }
        };
        if !remote_is_newer {
            return false;
        }
        if position.is_zero() {
            self.positions.remove(key);
            self.remember_cleared(key);
            return false;
        }
        let at_end = self
            .queue
            .items()
            .iter()
            .find(|item| item.track.key() == *key)
            .and_then(|item| parse_duration(&item.track.duration))
            .is_some_and(|duration| position.saturating_add(RESUME_END_MARGIN) >= duration);
        if at_end {
            self.positions.remove(key);
            self.remember_cleared(key);
            return false;
        }
        self.positions.set(key, position, now_secs());
        self.positions_cleared.remove(&key.to_string());
        let is_current = self
            .queue
            .current_track()
            .is_some_and(|track| track.key() == *key);
        if !is_current {
            return true;
        }
        match self.status {
            PlaybackStatus::Stopped => {
                self.resume_pending = Some(position);
                self.resume_track = Some(key.clone());
            }
            PlaybackStatus::Paused => {
                let _ = self.seek(position);
            }
            PlaybackStatus::Playing => {
                if self.current_position() <= REMOTE_APPLY_WINDOW {
                    let _ = self.seek(position);
                }
            }
        }
        true
    }

    /// Return the current playback mode for a provider.
    pub fn playback_mode(&self, provider: common_structs::ProviderId) -> PlaybackMode {
        self.settings.mode(provider)
    }

    /// Set the playback mode for a provider.
    pub fn set_playback_mode(
        &self,
        provider: common_structs::ProviderId,
        mode: PlaybackMode,
    ) -> Result<(), PlaybackError> {
        if !PlaybackMode::supported_for(provider).contains(&mode) {
            return Err(PlaybackError::UnsupportedMode(format!(
                "{mode:?} for {provider}"
            )));
        }
        self.settings
            .set_mode(provider, mode)
            .map_err(|error| PlaybackError::Sink(error.to_string()))
    }

    /// Whether offline mode is on.
    pub fn is_offline(&self) -> bool {
        self.offline
    }

    /// Turn offline mode on or off. While offline, the service only
    /// starts cached tracks. Enabling the mode stops an uncached
    /// current track and advances to the next cached track.
    pub async fn set_offline(&mut self, enabled: bool) -> Result<(), PlaybackError> {
        self.offline = enabled;
        self.events.publish(CoreEvent::Offline { enabled });
        if enabled
            && self
                .queue
                .current_track()
                .is_some_and(|track| !self.is_cached(track))
        {
            self.record_current_position();
            self.clear_resume();
            return self.start_next_cached().await;
        }
        self.publish_all();
        Ok(())
    }

    /// The path of a local-files track, from its source URL.
    fn local_path(track: &Track) -> Option<PathBuf> {
        if track.provider != ProviderId::Local {
            return None;
        }
        let source = track.source.as_ref()?;
        let path = source.url.strip_prefix("file://").unwrap_or(&source.url);
        Some(PathBuf::from(path))
    }

    /// Check whether a track has a cached audio file. A track counts
    /// as cached only with a valid key and a non-empty audio file.
    fn is_cached(&self, track: &Track) -> bool {
        // TIDAL audio streams only. It never counts as cached, so
        // offline mode always skips it.
        if track.provider == ProviderId::Tidal {
            return false;
        }
        if let Some(path) = Self::local_path(track) {
            return std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0);
        }
        let key = track.key();
        if !key.validate() {
            return false;
        }
        let Some(path) = key
            .existing_file_for_source(&self.cache_dir.join("downloads"), track.source.as_deref())
        else {
            return false;
        };
        std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > 0)
    }

    /// Whether playback can seek this track. A cached file is always
    /// seekable. A remote stream follows its source flag.
    fn track_seekable(&self, track: &Track) -> bool {
        if self.is_cached(track) {
            return true;
        }
        track.source.as_ref().is_none_or(|source| source.seekable)
    }

    /// The next cached track after the current track. With repeat all,
    /// the search wraps to the start of the queue once.
    fn next_cached_index(&self) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 {
            return None;
        }
        let current = self.queue.current_index();
        let start = current.map_or(0, |index| index + 1);
        for index in start..len {
            if self.is_cached(&self.queue.items()[index].track) {
                return Some(index);
            }
        }
        if self.queue.repeat() == RepeatMode::All {
            let end = current.map_or(0, |index| index + 1);
            for index in 0..end {
                if self.is_cached(&self.queue.items()[index].track) {
                    return Some(index);
                }
            }
        }
        None
    }

    /// The previous cached track before the current track. With repeat
    /// all, the search wraps to the end of the queue once. With repeat
    /// off, a first cached track restarts itself like a normal
    /// previous.
    fn previous_cached_index(&self) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 {
            return None;
        }
        let start = self.queue.current_index().unwrap_or(0);
        let mut index = start;
        while index > 0 {
            index -= 1;
            if self.is_cached(&self.queue.items()[index].track) {
                return Some(index);
            }
        }
        if self.queue.repeat() == RepeatMode::All {
            for index in (start..len).rev() {
                if self.is_cached(&self.queue.items()[index].track) {
                    return Some(index);
                }
            }
        } else if self.is_cached(&self.queue.items()[start].track) {
            return Some(start);
        }
        None
    }

    /// Start the next cached track, or stop playback when no cached
    /// track remains in the queue.
    async fn start_next_cached(&mut self) -> Result<(), PlaybackError> {
        match self.next_cached_index() {
            Some(index) => {
                self.queue.set_current(Some(index));
                self.start_current().await
            }
            None => {
                self.stop_playback();
                Ok(())
            }
        }
    }

    /// When enabled, tracks that are not in the download cache yet are queued
    /// for download and started automatically once the `Downloaded` status
    /// arrives. Tests and non-downloading clients leave this disabled.
    pub fn set_wait_for_downloads(&mut self, enabled: bool) {
        self.wait_for_downloads = enabled;
    }

    /// The current track when playback is waiting for its download.
    pub fn pending_download_track(&self) -> Option<Track> {
        if self.pending_start {
            self.queue.current_track().cloned()
        } else {
            None
        }
    }

    /// Tracks to cache ahead: the current track and the following queue
    /// items that use a download mode, up to `limit`. The daemon calls
    /// this instead of queueing an entire playlist, so a large feed
    /// cannot trigger hundreds of downloads.
    pub fn download_window(&self, limit: usize) -> Vec<Track> {
        if self.offline
            || limit == 0
            || (self.status == PlaybackStatus::Stopped && !self.pending_start)
        {
            return Vec::new();
        }
        let Some(current) = self.queue.current_index() else {
            return Vec::new();
        };
        self.queue
            .items()
            .iter()
            .skip(current)
            .map(|item| &item.track)
            .filter(|track| {
                track.provider != ProviderId::Local
                    && track.provider != ProviderId::Tidal
                    && self.settings.mode(track.provider) != PlaybackMode::Stream
            })
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn events(&self) -> EventBus {
        self.events.clone()
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        PlaybackSnapshot {
            status: self.status,
            current_index: self.queue.current_index(),
            current: self.queue.current_track().cloned(),
            position_secs: self.current_position().as_secs_f64(),
            volume: self.volume,
            repeat: self.queue.repeat(),
            shuffle: self.queue.shuffle(),
            source_kind: self.source_kind,
        }
    }

    /// Load the listen history from the state directory. The daemon
    /// calls this at startup; without it the history stays in memory.
    pub fn set_history_path(&mut self, path: &Path) {
        self.history_path = Some(path.to_path_buf());
        self.history = History::load(path);
    }

    /// Listen history, newest first.
    pub fn history(&self) -> Vec<HistoryEntry> {
        self.history.entries()
    }

    /// Record the in-progress play when it ends. A play below the
    /// threshold leaves no record.
    fn record_current_play(&mut self, completed: bool) {
        let Some(play) = self.current_play.take() else {
            return;
        };
        let played = self.current_position().saturating_sub(play.start_position);
        if played.as_secs_f64() < HISTORY_MIN_PLAY_SECS {
            return;
        }
        let entry = HistoryEntry {
            provider: play.track.provider,
            track_id: play.track.track_id.clone(),
            title: play.track.title.clone(),
            author: play.track.author.clone(),
            album: play.track.album.clone(),
            duration: play.track.duration.clone(),
            started_at: play.started_at,
            played_secs: played.as_secs_f64(),
            completed,
        };
        let rewrote = self.history.push(entry.clone(), now_unix());
        if let Some(path) = self.history_path.clone() {
            let result = if rewrote {
                self.history.save(&path)
            } else {
                History::append_entry(&path, &entry)
            };
            if let Err(error) = result {
                log::warn!("could not write listen history {}: {error}", path.display());
            }
        }
    }

    /// Start the history record for a track that starts to play. A
    /// stream-error restart keeps the record of the play in progress.
    fn begin_play(&mut self, track: &Track, was_restart: bool) {
        if was_restart
            && self
                .current_play
                .as_ref()
                .is_some_and(|play| play.track.key() == track.key())
        {
            return;
        }
        self.current_play = Some(CurrentPlay {
            track: track.clone(),
            started_at: now_unix(),
            start_position: self.current_position(),
        });
        self.scrobbled = false;
        if self.scrobble_tx.is_some() && Self::scrobbles(track) {
            let started_at = self
                .current_play
                .as_ref()
                .map_or_else(now_unix, |play| play.started_at);
            self.emit_scrobble(ScrobbleEvent::NowPlaying {
                track: track.clone(),
                started_at,
            });
        }
    }

    /// Current position, including the time elapsed since the last play,
    /// resume or seek.
    pub fn current_position(&self) -> Duration {
        match self.started_at {
            Some(started_at) => self.position.saturating_add(started_at.elapsed()),
            None => self.position,
        }
    }

    /// Clamp a pending restart position to the current track duration.
    fn clamp_pending_position(&self, position: Duration) -> Duration {
        self.queue
            .current_track()
            .and_then(|track| parse_duration(&track.duration))
            .map_or(position, |duration| position.min(duration))
    }

    /// Clamp a restored position to the track duration. Return zero
    /// when the position is at or near the end of the track, so
    /// playback does not start at the end of the track.
    fn resume_position(&self, position: Duration) -> Duration {
        let position = self.clamp_pending_position(position);
        let at_end = self
            .queue
            .current_track()
            .and_then(|track| parse_duration(&track.duration))
            .is_some_and(|duration| position.saturating_add(RESUME_END_MARGIN) >= duration);
        if at_end { Duration::ZERO } else { position }
    }

    fn freeze_position(&mut self) {
        self.position = self.current_position();
        self.started_at = None;
    }

    /// Save the current track's position in the map.
    fn record_current_position(&mut self) {
        let position = self.current_position();
        self.record_position(position);
    }

    /// Save an exact position for the current track.
    fn record_position(&mut self, position: Duration) {
        let Some(track) = self.queue.current_track().cloned() else {
            return;
        };
        let key = track.key();
        let position = self.resume_position(position);
        if position.is_zero() {
            self.remember_cleared(&key);
        } else {
            self.positions_cleared.remove(&key.to_string());
        }
        self.positions.set(&key, position, now_secs());
        if position.is_zero() {
            return;
        }
        let (feed_url, enclosure_url) = Self::sync_identity(&track);
        self.emit_sync(PositionSyncEvent::Write {
            key,
            position,
            duration: parse_duration(&track.duration),
            completed: false,
            feed_url,
            enclosure_url,
        });
    }

    /// Clear the restored resume position.
    fn clear_resume(&mut self) {
        self.resume_pending = None;
        self.resume_track = None;
    }

    /// Take the restored resume position when it belongs to `key`.
    fn take_resume_for(&mut self, key: &TrackKey) -> Option<Duration> {
        let matches = self.resume_track.as_ref() == Some(key);
        self.resume_track = None;
        let pending = self.resume_pending.take();
        if matches { pending } else { None }
    }

    pub fn queue_snapshot(&self) -> crate::model::QueueSnapshot {
        self.queue.snapshot()
    }

    /// Poll the audio sink, publish progress and advance automatically when a
    /// track ends.
    pub async fn tick(&mut self) -> Result<(), PlaybackError> {
        if self.restart_pending.is_some() {
            self.try_pending_restart().await;
            if self.restart_pending.is_some() {
                return Ok(());
            }
        }

        if self.status == PlaybackStatus::Playing {
            if self.sink.take_stream_error() {
                let position = self
                    .sink
                    .position()
                    .unwrap_or_else(|| self.current_position());
                self.events.publish(CoreEvent::Error {
                    message: "the audio stream failed; restarting the track".to_string(),
                });
                self.restart_pending = Some(position);
                self.restart_at = Some(Instant::now());
                self.restart_delay = STREAM_RESTART_RETRY;
                self.try_pending_restart().await;
                return Ok(());
            }
            if self.sink.is_finished() {
                self.on_track_finished().await?;
            } else {
                self.maybe_scrobble();
                self.publish_playback();
            }
        }
        Ok(())
    }

    /// Retry a pending restart after a failed output stream.
    async fn try_pending_restart(&mut self) {
        if self.restart_pending.is_none() {
            return;
        }
        if self.restart_at.is_some_and(|at| Instant::now() < at) {
            return;
        }

        match self.start_current().await {
            Ok(()) => {
                if self.restart_pending.is_some() {
                    if self.pending_start {
                        // The track waits for a download. The download
                        // completion applies the pending position.
                        self.restart_at = Some(Instant::now() + self.restart_delay);
                    } else {
                        self.restart_pending = None;
                        self.restart_at = None;
                        self.restart_delay = STREAM_RESTART_RETRY;
                    }
                } else {
                    self.restart_at = None;
                    self.restart_delay = STREAM_RESTART_RETRY;
                }
            }
            Err(_) => {
                self.restart_at = Some(Instant::now() + self.restart_delay);
                self.restart_delay = (self.restart_delay * 2).min(STREAM_RESTART_MAX_DELAY);
            }
        }
    }

    /// Apply a command from an API/MPRIS/MCP client.
    pub async fn handle_command(&mut self, command: PlaybackCommand) -> Result<(), PlaybackError> {
        let clears_restart = matches!(
            &command,
            PlaybackCommand::PlayPlaylist(_)
                | PlaybackCommand::PlayTrack(_)
                | PlaybackCommand::Stop
                | PlaybackCommand::PlayIndex(_)
                | PlaybackCommand::Next
                | PlaybackCommand::Previous
                | PlaybackCommand::Pause
                | PlaybackCommand::Clear
                | PlaybackCommand::SetOffline(_)
        );
        // Pause never clears the resume position. Pause does nothing
        // while stopped, and the position is already consumed while
        // playing. MPRIS Pause reaches this path, so it must keep
        // the position for the next play.
        let clears_resume = clears_restart && !matches!(&command, PlaybackCommand::Pause);
        if clears_restart {
            self.restart_pending = None;
            self.restart_at = None;
            self.restart_delay = STREAM_RESTART_RETRY;
        }
        if clears_resume {
            self.clear_resume();
        }

        match command {
            PlaybackCommand::PlayPlaylist(tracks) => self.play_playlist(tracks).await,
            PlaybackCommand::PlayTrack(track) => self.play_track(track).await,
            PlaybackCommand::Enqueue(track) => {
                self.enqueue(track);
                Ok(())
            }
            PlaybackCommand::Remove(index) => self.remove(index).await,
            PlaybackCommand::MoveItem { from, to } => {
                self.move_item(from, to);
                Ok(())
            }
            PlaybackCommand::Clear => self.clear(),
            PlaybackCommand::Stop => {
                self.stop();
                Ok(())
            }
            PlaybackCommand::PlayIndex(index) => self.play_index(index).await,
            PlaybackCommand::Pause => self.pause(),
            PlaybackCommand::Resume => self.play().await,
            PlaybackCommand::Toggle => self.toggle().await,
            PlaybackCommand::Next => self.next_track().await,
            PlaybackCommand::Previous => self.previous_track().await,
            PlaybackCommand::Seek(position) => {
                if self.restart_pending.is_some() {
                    self.restart_pending = Some(self.clamp_pending_position(position));
                    Ok(())
                } else if self.resume_pending.is_some() {
                    self.resume_pending = Some(self.clamp_pending_position(position));
                    Ok(())
                } else {
                    self.seek(position)
                }
            }
            PlaybackCommand::SeekBy(delta) => {
                if !delta.is_finite() {
                    return Err(PlaybackError::InvalidPosition);
                }
                let base = self
                    .restart_pending
                    .or(self.resume_pending)
                    .unwrap_or_else(|| self.current_position());
                let position = (base.as_secs_f64() + delta).max(0.0);
                let position = Duration::try_from_secs_f64(position)
                    .map_err(|_| PlaybackError::InvalidPosition)?;
                if self.restart_pending.is_some() {
                    self.restart_pending = Some(self.clamp_pending_position(position));
                    Ok(())
                } else if self.resume_pending.is_some() {
                    self.resume_pending = Some(self.clamp_pending_position(position));
                    Ok(())
                } else {
                    self.seek(position)
                }
            }
            PlaybackCommand::SetVolume(volume) => self.set_volume(volume),
            PlaybackCommand::SetShuffle(enabled) => {
                self.set_shuffle(enabled);
                Ok(())
            }
            PlaybackCommand::SetRepeat(repeat) => {
                self.set_repeat(repeat);
                Ok(())
            }
            PlaybackCommand::SetOffline(enabled) => self.set_offline(enabled).await,
        }
    }

    /// Snapshot of the state that should survive a restart.
    pub fn persisted_state(&self) -> PersistedState {
        let current_position = self.current_position();
        let mut positions = self.positions.clone();
        if self.status != PlaybackStatus::Stopped
            && let Some(track) = self.queue.current_track()
        {
            let position = self.resume_position(current_position);
            positions.set(&track.key(), position, now_secs());
        }
        PersistedState {
            version: STATE_VERSION,
            tracks: self
                .queue
                .items()
                .iter()
                .map(|item| item.track.clone())
                .collect(),
            original_tracks: self.queue.original_tracks(),
            current: self.queue.current_index(),
            repeat: self.queue.repeat(),
            shuffle: self.queue.shuffle(),
            volume: self.volume,
            position_secs: current_position.as_secs_f64(),
            positions,
        }
    }

    pub fn save_state(&self, path: &Path) -> Result<(), StateError> {
        self.persisted_state().save(path)
    }

    pub fn load_state(&mut self, path: &Path) -> Result<(), StateError> {
        let state = PersistedState::load(path)?;
        self.restore_state(&state)
            .map_err(|error| StateError::Restore(error.to_string()))
    }

    pub fn restore_state(&mut self, state: &PersistedState) -> Result<(), PlaybackError> {
        self.queue.restore(
            state.tracks.clone(),
            state.original_tracks.clone(),
            state.current,
            state.repeat,
            state.shuffle,
        );
        self.volume = state.volume.min(100);
        self.positions = state.positions.clone();
        let queue_keys: Vec<TrackKey> = self
            .queue
            .items()
            .iter()
            .map(|item| item.track.key())
            .collect();
        self.positions.retain_for(&queue_keys);
        // State validation checks finiteness only, so a hand-edited
        // state file can hold a huge finite value that overflows a
        // Duration. Fall back to zero instead of panicking.
        self.position =
            Duration::try_from_secs_f64(state.position_secs.max(0.0)).unwrap_or(Duration::ZERO);
        self.resume_pending = None;
        self.resume_track = None;
        if let Some(key) = self.queue.current_track().map(|track| track.key()) {
            let seekable = self
                .queue
                .current_track()
                .is_some_and(|track| self.track_seekable(track));
            if seekable {
                // Resume at the saved position on the first start
                // after restore. A tick never consumes this position:
                // the daemon stays stopped until the user presses play.
                self.position = self.resume_position(self.position);
            } else {
                self.position = Duration::ZERO;
            }
            if self.position.is_zero() {
                self.positions.remove(&key);
            } else {
                self.positions.set(&key, self.position, now_secs());
                self.resume_pending = Some(self.position);
                self.resume_track = Some(key);
            }
        } else {
            self.position = Duration::ZERO;
        }
        self.restart_pending = None;
        self.restart_at = None;
        self.restart_delay = STREAM_RESTART_RETRY;
        self.started_at = None;
        self.pending_start = false;
        self.reload_on_resume = None;
        self.sink_source = None;
        self.reset_output_muted();
        self.status = PlaybackStatus::Stopped;
        self.source_kind = None;
        self.current_play = None;
        self.sink
            .set_volume(self.volume)
            .map_err(|error| PlaybackError::Sink(error.to_string()))?;
        self.publish_all();
        Ok(())
    }

    pub async fn play_playlist(&mut self, tracks: Vec<Track>) -> Result<(), PlaybackError> {
        self.reload_on_resume = None;
        self.reset_output_muted();
        self.record_current_position();
        self.clear_resume();
        self.queue.replace(tracks);
        let keys: Vec<TrackKey> = self
            .queue
            .items()
            .iter()
            .map(|item| item.track.key())
            .collect();
        self.positions.retain_for(&keys);
        self.start_current().await
    }

    pub async fn play_track(&mut self, track: Track) -> Result<(), PlaybackError> {
        if self.offline && !self.is_cached(&track) {
            return Err(PlaybackError::NotCached);
        }
        self.reload_on_resume = None;
        self.reset_output_muted();
        self.record_current_position();
        self.clear_resume();
        self.queue.play_now(track);
        self.start_current().await
    }

    /// Make `track` the current track and pause it at the start. A web
    /// client uses this to play a video format with its own audio.
    pub fn prepare_track(&mut self, track: Track) -> Result<(), PlaybackError> {
        if self.offline && !self.is_cached(&track) {
            return Err(PlaybackError::NotCached);
        }
        self.record_current_position();
        self.record_current_play(false);
        self.clear_resume();
        let _ = self.sink.stop();
        self.sink_source = None;
        self.queue.play_now(track.clone());
        self.status = PlaybackStatus::Paused;
        self.position = Duration::ZERO;
        self.started_at = None;
        self.pending_start = false;
        self.source_kind = None;
        self.reset_output_muted();
        self.restart_pending = None;
        self.restart_at = None;
        self.restart_delay = STREAM_RESTART_RETRY;
        self.reload_on_resume = Some(Duration::ZERO);
        self.record_position(Duration::ZERO);
        self.begin_play(&track, false);
        self.publish_all();
        Ok(())
    }

    /// Switch the current track to one of its media formats in place.
    /// Keep the queue and current index. `position` overrides the saved
    /// position and `play` overrides the play state. Omit both to keep
    /// the current position and play state.
    pub async fn select_format(
        &mut self,
        format_id: &str,
        position: Option<Duration>,
        play: Option<bool>,
    ) -> Result<Track, PlaybackError> {
        let current = self
            .queue
            .current_track()
            .cloned()
            .ok_or(PlaybackError::NoCurrentTrack)?;
        let format = current
            .formats
            .iter()
            .find(|format| format.id == format_id)
            .cloned()
            .ok_or_else(|| PlaybackError::UnknownFormat(format_id.to_string()))?;
        let key = current.key();
        let old_source = current.source.clone();
        let changed = self.queue.set_track_source(&key, format.source);
        let updated = self
            .queue
            .current_track()
            .cloned()
            .ok_or(PlaybackError::NoCurrentTrack)?;
        if !changed {
            return Ok(updated);
        }
        if self.offline && !self.is_cached(&updated) {
            if let Some(old) = old_source {
                self.queue.set_track_source(&key, *old);
            }
            return Err(PlaybackError::NotCached);
        }
        let target =
            self.clamp_pending_position(position.unwrap_or_else(|| self.current_position()));
        let should_play = play.unwrap_or(self.status == PlaybackStatus::Playing);
        if should_play {
            if self.status == PlaybackStatus::Paused
                && self.reload_on_resume.is_some()
                && self
                    .sink_source
                    .as_ref()
                    .is_some_and(|(source, _)| updated.source.as_deref() == Some(source))
            {
                let kind = self.sink_source.as_ref().map(|(_, kind)| *kind);
                if self.sink.seek(target).is_ok() && self.sink.resume().is_ok() {
                    self.reload_on_resume = None;
                    self.restart_pending = None;
                    self.restart_at = None;
                    self.restart_delay = STREAM_RESTART_RETRY;
                    self.pending_start = false;
                    self.status = PlaybackStatus::Playing;
                    self.position = target;
                    self.started_at = Some(Instant::now());
                    self.source_kind = kind;
                    self.record_position(target);
                    self.begin_play(&updated, true);
                    self.publish_all();
                    return Ok(updated);
                }
            }
            self.restart_pending = Some(target);
            self.restart_at = None;
            self.restart_delay = STREAM_RESTART_RETRY;
            self.pending_start = false;
            if let Err(error) = self.start_current().await {
                self.restart_pending = None;
                if let Some(old) = old_source {
                    self.queue.set_track_source(&key, *old);
                }
                self.publish_all();
                return Err(error);
            }
            return Ok(updated);
        }
        let was_stopped = self.status == PlaybackStatus::Stopped;
        if was_stopped {
            let _ = self.sink.stop();
            self.sink_source = None;
        } else {
            let _ = self.sink.pause();
        }
        self.restart_pending = None;
        self.restart_at = None;
        self.restart_delay = STREAM_RESTART_RETRY;
        self.pending_start = false;
        self.position = target;
        self.started_at = None;
        self.source_kind = None;
        if was_stopped {
            self.reload_on_resume = None;
        } else {
            self.status = PlaybackStatus::Paused;
            self.reload_on_resume = Some(target);
        }
        self.record_position(target);
        self.publish_all();
        Ok(updated)
    }

    pub fn enqueue(&mut self, track: Track) {
        self.queue.enqueue(track);
        self.publish_queue();
    }

    pub fn enqueue_next(&mut self, track: Track) {
        self.queue.enqueue_next(track);
        self.publish_queue();
    }

    /// Fill empty queue durations from cached files.
    pub fn fill_missing_durations(
        &mut self,
        durations: &std::collections::HashMap<TrackKey, String>,
    ) -> bool {
        let changed = self.queue.fill_missing_durations(durations);
        if changed {
            self.publish_all();
        }
        changed
    }

    pub async fn remove(&mut self, index: usize) -> Result<(), PlaybackError> {
        let was_current = self.queue.current_index() == Some(index);
        if let Some(removed) = self.queue.remove(index) {
            self.positions.remove(&removed.track.key());
        }
        if was_current {
            self.restart_pending = None;
            self.clear_resume();
            self.restart_at = None;
            self.restart_delay = STREAM_RESTART_RETRY;
            self.start_current().await
        } else {
            self.publish_all();
            Ok(())
        }
    }

    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        let moved = self.queue.move_item(from, to);
        if moved {
            self.publish_all();
        }
        moved
    }

    pub fn clear(&mut self) -> Result<(), PlaybackError> {
        self.record_current_play(false);
        let _ = self.sink.stop();
        self.queue.clear();
        self.positions.clear();
        self.status = PlaybackStatus::Stopped;
        self.position = Duration::ZERO;
        self.source_kind = None;
        self.pending_start = false;
        self.reload_on_resume = None;
        self.sink_source = None;
        self.reset_output_muted();
        self.restart_pending = None;
        self.clear_resume();
        self.restart_at = None;
        self.restart_delay = STREAM_RESTART_RETRY;
        self.publish_all();
        Ok(())
    }

    pub fn stop(&mut self) {
        self.record_current_position();
        self.stop_playback();
    }

    pub async fn play_index(&mut self, index: usize) -> Result<(), PlaybackError> {
        if self.offline {
            let Some(track) = self.queue.items().get(index).map(|item| &item.track) else {
                return Err(PlaybackError::IndexOutOfBounds);
            };
            if !self.is_cached(track) {
                return Err(PlaybackError::NotCached);
            }
        }
        self.record_current_position();
        self.clear_resume();
        if !self.queue.play_index(index) {
            return Err(PlaybackError::IndexOutOfBounds);
        }
        self.start_current().await
    }

    pub fn pause(&mut self) -> Result<(), PlaybackError> {
        if self.status == PlaybackStatus::Playing {
            self.sink
                .pause()
                .map_err(|error| PlaybackError::Sink(error.to_string()))?;
            self.freeze_position();
            self.record_current_position();
            self.status = PlaybackStatus::Paused;
            self.publish_playback();
        }
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), PlaybackError> {
        if self.status == PlaybackStatus::Paused {
            self.sink
                .resume()
                .map_err(|error| PlaybackError::Sink(error.to_string()))?;
            self.started_at = Some(Instant::now());
            self.status = PlaybackStatus::Playing;
            self.publish_playback();
        }
        Ok(())
    }

    /// Play: no-op while playing, resume while paused, and start the
    /// current track while stopped. This is the client "play" action;
    /// it keeps a restored `resume_pending` position for the first start.
    pub async fn play(&mut self) -> Result<(), PlaybackError> {
        match self.status {
            PlaybackStatus::Playing => Ok(()),
            PlaybackStatus::Paused => {
                if let Some(position) = self.reload_on_resume.take() {
                    self.restart_pending = Some(position);
                    self.restart_at = None;
                    self.restart_delay = STREAM_RESTART_RETRY;
                    self.pending_start = false;
                    self.start_current().await
                } else {
                    self.resume()
                }
            }
            PlaybackStatus::Stopped => self.start_current().await,
        }
    }

    pub async fn toggle(&mut self) -> Result<(), PlaybackError> {
        match self.status {
            PlaybackStatus::Playing => self.pause(),
            PlaybackStatus::Paused => self.play().await,
            PlaybackStatus::Stopped => self.start_current().await,
        }
    }

    pub async fn next_track(&mut self) -> Result<(), PlaybackError> {
        self.record_current_position();
        self.advance_next().await
    }

    async fn advance_next(&mut self) -> Result<(), PlaybackError> {
        self.clear_resume();
        self.reset_output_muted();
        if self.offline {
            return self.start_next_cached().await;
        }
        match self.queue.next_index() {
            Some(index) => {
                self.queue.set_current(Some(index));
                self.start_current().await
            }
            None => {
                self.stop_playback();
                Ok(())
            }
        }
    }

    pub async fn previous_track(&mut self) -> Result<(), PlaybackError> {
        self.record_current_position();
        self.clear_resume();
        if self.offline {
            return match self.previous_cached_index() {
                Some(index) => {
                    self.queue.set_current(Some(index));
                    self.start_current().await
                }
                None => {
                    self.stop_playback();
                    Ok(())
                }
            };
        }
        match self.queue.previous_index() {
            Some(index) => {
                self.queue.set_current(Some(index));
                self.start_current().await
            }
            None => {
                self.stop_playback();
                Ok(())
            }
        }
    }

    pub fn seek(&mut self, position: Duration) -> Result<(), PlaybackError> {
        if let Some(pending) = self.reload_on_resume.as_mut() {
            *pending = position;
            self.position = position;
            self.started_at = None;
            self.record_position(position);
            self.publish_playback();
            return Ok(());
        }
        self.sink
            .seek(position)
            .map_err(|error| PlaybackError::Sink(error.to_string()))?;
        self.position = position;
        self.started_at = if self.status == PlaybackStatus::Playing {
            Some(Instant::now())
        } else {
            None
        };
        self.record_position(position);
        self.publish_playback();
        Ok(())
    }

    pub fn set_volume(&mut self, volume: u8) -> Result<(), PlaybackError> {
        let volume = volume.min(100);
        self.sink
            .set_volume(volume)
            .map_err(|error| PlaybackError::Sink(error.to_string()))?;
        self.volume = volume;
        self.publish_playback();
        Ok(())
    }

    /// Silence or restore the audio output without changing the volume.
    pub fn set_output_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        if self.output_muted == muted {
            return Ok(());
        }
        self.sink
            .set_output_muted(muted)
            .map_err(|error| PlaybackError::Sink(error.to_string()))?;
        self.output_muted = muted;
        Ok(())
    }

    /// Clear a held output mute and tell the sink, if it was muted.
    fn reset_output_muted(&mut self) {
        if self.output_muted {
            self.output_muted = false;
            let _ = self.sink.set_output_muted(false);
        }
    }

    pub fn output_muted(&self) -> bool {
        self.output_muted
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.queue.set_repeat(repeat);
        self.publish_all();
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        let seed = fastrand::u64(..);
        self.set_shuffle_with_seed(enabled, seed);
    }

    pub fn set_shuffle_with_seed(&mut self, enabled: bool, seed: u64) {
        self.queue.set_shuffle_with_seed(enabled, seed);
        self.publish_all();
    }

    pub async fn on_track_finished(&mut self) -> Result<(), PlaybackError> {
        self.reset_output_muted();
        self.record_current_play(true);
        let finished = self.queue.current_track().cloned();
        if let Some(track) = &finished {
            let key = track.key();
            self.events.publish(CoreEvent::TrackEnded {
                track_id: key.clone(),
            });
            self.positions.remove(&key);
            self.remember_cleared(&key);
            let (feed_url, enclosure_url) = Self::sync_identity(track);
            self.emit_sync(PositionSyncEvent::Finished {
                key,
                duration: parse_duration(&track.duration),
                feed_url,
                enclosure_url,
            });
        }
        if self.queue.repeat() == RepeatMode::One {
            return self.start_current().await;
        }
        self.advance_next().await
    }

    pub async fn on_download_failed(&mut self, key: &TrackKey) {
        self.events.publish(CoreEvent::Error {
            message: format!("download failed for {key}"),
        });
        if self
            .queue
            .current_track()
            .is_some_and(|track| track.key() == *key)
        {
            self.pending_start = false;
            self.reload_on_resume = None;
            self.restart_pending = None;
            self.clear_resume();
            self.restart_at = None;
            self.restart_delay = STREAM_RESTART_RETRY;
            let _ = self.next_track().await;
        }
    }

    /// Mark every queued track as not downloaded, except the kept
    /// track, and publish the new queue. Call this after the cached
    /// files are gone.
    pub fn reset_download_statuses(&mut self, keep: Option<&TrackKey>) {
        self.queue.reset_download_statuses(keep);
        self.publish_queue();
    }

    pub async fn set_download_status(
        &mut self,
        key: &TrackKey,
        status: common_structs::MusicDownloadStatus,
    ) {
        if self.queue.set_download_status(key, status) {
            self.events.publish(CoreEvent::DownloadStatus {
                track_id: key.clone(),
                status,
            });
        }
        if status == common_structs::MusicDownloadStatus::Downloaded
            && self.pending_start
            && self
                .queue
                .current_track()
                .is_some_and(|track| track.key() == *key)
        {
            self.pending_start = false;
            let _ = self.start_current().await;
        }
    }

    async fn start_current(&mut self) -> Result<(), PlaybackError> {
        self.reload_on_resume = None;
        // Skip uncached tracks while offline. The loop advances the
        // current track until it finds a cached track or none remains.
        loop {
            let Some(track) = self.queue.current_track().cloned() else {
                self.stop_playback();
                return Ok(());
            };

            if self.offline && !self.is_cached(&track) {
                match self.next_cached_index() {
                    Some(index) => {
                        self.queue.set_current(Some(index));
                        continue;
                    }
                    None => {
                        self.stop_playback();
                        return Ok(());
                    }
                }
            }

            return self.start_current_inner(track).await;
        }
    }

    async fn start_current_inner(&mut self, track: Track) -> Result<(), PlaybackError> {
        // A new track ends the in-progress play. A stream-error
        // restart keeps the same play: the restart flag is still set.
        if self.restart_pending.is_none() {
            self.record_current_play(false);
        }
        if let Some(path) = Self::local_path(&track) {
            return self.start_file(track, path);
        }
        // TIDAL audio streams only. A cache file never plays for
        // it, even when a file exists on disk.
        if track.provider != ProviderId::Tidal
            && let Some(path) = track.key().existing_file_for_source(
                &self.cache_dir.join("downloads"),
                track.source.as_deref(),
            )
        {
            return self.start_file(track, path);
        }
        if self.offline && track.provider == ProviderId::Tidal {
            return self.fail_start("TIDAL tracks do not play in offline mode".to_string());
        }

        let mode = self.settings.mode(track.provider);
        // Resolve a fresh source at play time. Providers with
        // expiring URLs own this step. Other tracks keep the
        // source they carry.
        let resolved = if matches!(
            mode,
            PlaybackMode::Stream | PlaybackMode::StreamThenDownload
        ) {
            match self.resolver.resolve(&track).await {
                Ok(source) => source,
                Err(error) => return self.fail_start(error),
            }
        } else {
            None
        };
        let source = resolved.as_ref().or(track.source.as_deref());
        // A stream with no remote source cannot play. Fail now
        // instead of waiting for a download that never starts.
        if mode == PlaybackMode::Stream && source.is_none() {
            return self.fail_start("track has no stream source".to_string());
        }
        if matches!(
            mode,
            PlaybackMode::Stream | PlaybackMode::StreamThenDownload
        ) && let Some(source) = source
        {
            match self.streams.open(source).await {
                Ok(reader) => return self.start_stream(track, reader),
                Err(error) => {
                    if mode == PlaybackMode::StreamThenDownload && self.wait_for_downloads {
                        self.wait_for_download();
                        return Ok(());
                    }
                    return self.fail_start(format!("could not open the stream: {error}"));
                }
            }
        }

        if self.wait_for_downloads {
            self.wait_for_download();
            return Ok(());
        }

        let path = track
            .key()
            .download_file(&self.cache_dir.join("downloads"), "mp4");
        self.start_file(track, path)
    }

    fn wait_for_download(&mut self) {
        self.pending_start = true;
        self.status = PlaybackStatus::Stopped;
        self.position = self.restart_pending.unwrap_or(Duration::ZERO);
        self.started_at = None;
        self.source_kind = None;
        self.sink_source = None;
        self.publish_all();
    }

    fn start_file(&mut self, track: Track, path: PathBuf) -> Result<(), PlaybackError> {
        self.pending_start = false;
        if let Err(error) = self.sink.play(&track, PlaybackSource::File(path)) {
            return self.fail_start(error.to_string());
        }
        self.finish_start(&track, PlaybackSourceKind::File, true)
    }

    fn start_stream(&mut self, track: Track, reader: StreamReader) -> Result<(), PlaybackError> {
        self.pending_start = false;
        let seekable = reader.seekable;
        if let Err(error) = self.sink.play(&track, PlaybackSource::Stream(reader)) {
            return self.fail_start(error.to_string());
        }
        self.finish_start(&track, PlaybackSourceKind::Stream, seekable)
    }

    fn finish_start(
        &mut self,
        track: &Track,
        source_kind: PlaybackSourceKind,
        seekable: bool,
    ) -> Result<(), PlaybackError> {
        let was_restart = self.restart_pending.is_some();
        self.status = PlaybackStatus::Playing;
        self.position = Duration::ZERO;
        self.started_at = Some(Instant::now());
        self.source_kind = Some(source_kind);
        self.sink_source = track
            .source
            .as_deref()
            .cloned()
            .map(|source| (source, source_kind));
        self.sink
            .set_volume(self.volume)
            .map_err(|error| PlaybackError::Sink(error.to_string()))?;
        self.sink
            .set_output_muted(self.output_muted)
            .map_err(|error| PlaybackError::Sink(error.to_string()))?;
        if track.duration.is_empty()
            && let Some(duration) = self.sink.duration()
        {
            self.queue.set_current_duration(format_duration(duration));
        }
        self.publish_all();

        let key = track.key();
        let restart_position = self.restart_pending.take();
        let resume_position = self.take_resume_for(&key);
        let stored_position = self.positions.get(&key);
        let position = if seekable {
            restart_position
                .or(resume_position)
                .or_else(|| stored_position.map(|position| self.resume_position(position)))
        } else {
            // A non-seekable stream always starts from zero.
            self.positions.remove(&key);
            None
        };
        if let Some(position) = position {
            self.restart_at = None;
            self.restart_delay = STREAM_RESTART_RETRY;
            if !position.is_zero() {
                // A failed seek must not fail the start.
                let _ = self.seek(position);
            }
        } else if !seekable {
            self.restart_at = None;
            self.restart_delay = STREAM_RESTART_RETRY;
        }
        self.begin_play(track, was_restart);
        let (feed_url, enclosure_url) = Self::sync_identity(track);
        self.emit_sync(PositionSyncEvent::Read {
            key,
            feed_url,
            enclosure_url,
        });
        Ok(())
    }

    fn fail_start(&mut self, message: String) -> Result<(), PlaybackError> {
        self.status = PlaybackStatus::Stopped;
        self.position = Duration::ZERO;
        self.started_at = None;
        self.pending_start = false;
        self.reload_on_resume = None;
        self.sink_source = None;
        self.reset_output_muted();
        self.source_kind = None;
        self.events.publish(CoreEvent::Error {
            message: message.clone(),
        });
        self.publish_all();
        Err(PlaybackError::Sink(message))
    }

    fn stop_playback(&mut self) {
        self.record_current_play(false);
        let _ = self.sink.stop();
        self.status = PlaybackStatus::Stopped;
        self.position = Duration::ZERO;
        self.started_at = None;
        self.pending_start = false;
        self.reload_on_resume = None;
        self.sink_source = None;
        self.reset_output_muted();
        self.source_kind = None;
        self.restart_pending = None;
        self.clear_resume();
        self.restart_at = None;
        self.restart_delay = STREAM_RESTART_RETRY;
        self.publish_all();
    }

    fn publish_playback(&self) {
        self.events.publish(CoreEvent::Playback(self.snapshot()));
    }

    fn publish_queue(&self) {
        self.events.publish(CoreEvent::Queue(self.queue.snapshot()));
    }

    fn publish_all(&self) {
        self.publish_playback();
        self.publish_queue();
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn format_duration(duration: Duration) -> String {
    format_duration_secs(duration.as_secs_f64().round() as u64)
}

/// Parse a `H:MM:SS` or `M:SS` duration string.
fn parse_duration(value: &str) -> Option<Duration> {
    if value.is_empty() {
        return None;
    }
    let mut seconds = 0u64;
    for part in value.split(':') {
        let part: u64 = part.trim().parse().ok()?;
        seconds = seconds.checked_mul(60)?.checked_add(part)?;
    }
    Some(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::CoreEvent;
    use async_trait::async_trait;
    use common_structs::MusicDownloadStatus;
    use std::path::PathBuf;

    #[derive(Default)]
    struct MockSink {
        plays: Vec<(String, PathBuf)>,
        sources: Vec<PlaybackSourceKind>,
        actions: Vec<&'static str>,
        seeks: Vec<Duration>,
        volume: u8,
        output_muted: bool,
        finished: bool,
        stream_error: bool,
        position: Option<Duration>,
        play_failures: usize,
        seek_fails: bool,
        duration: Option<Duration>,
    }

    impl AudioSink for MockSink {
        type Error = std::io::Error;

        fn play(&mut self, track: &Track, source: PlaybackSource) -> Result<(), Self::Error> {
            if self.play_failures > 0 {
                self.play_failures -= 1;
                self.actions.push("play-failed");
                return Err(std::io::Error::other("play failed"));
            }
            let (kind, path) = match source {
                PlaybackSource::File(path) => (PlaybackSourceKind::File, path),
                PlaybackSource::Stream(_) => (PlaybackSourceKind::Stream, PathBuf::new()),
            };
            self.plays.push((track.track_id.clone(), path));
            self.sources.push(kind);
            self.actions.push("play");
            Ok(())
        }

        fn pause(&mut self) -> Result<(), Self::Error> {
            self.actions.push("pause");
            Ok(())
        }

        fn resume(&mut self) -> Result<(), Self::Error> {
            self.actions.push("resume");
            Ok(())
        }

        fn stop(&mut self) -> Result<(), Self::Error> {
            self.actions.push("stop");
            Ok(())
        }

        fn seek(&mut self, position: Duration) -> Result<(), Self::Error> {
            self.actions.push("seek");
            self.seeks.push(position);
            if self.seek_fails {
                return Err(std::io::Error::other("seek failed"));
            }
            Ok(())
        }

        fn set_volume(&mut self, volume: u8) -> Result<(), Self::Error> {
            self.volume = volume;
            self.actions.push("volume");
            Ok(())
        }

        fn set_output_muted(&mut self, muted: bool) -> Result<(), Self::Error> {
            self.output_muted = muted;
            self.actions.push(if muted { "mute" } else { "unmute" });
            Ok(())
        }

        fn is_finished(&self) -> bool {
            self.finished
        }

        fn take_stream_error(&mut self) -> bool {
            std::mem::take(&mut self.stream_error)
        }

        fn position(&self) -> Option<Duration> {
            self.position
        }

        fn duration(&self) -> Option<Duration> {
            self.duration
        }
    }

    fn tracks(count: usize) -> Vec<Track> {
        (0..count)
            .map(|index| Track {
                provider: common_structs::ProviderId::Youtube,
                track_id: format!("video-{index}"),
                title: format!("Track {index}"),
                author: "Artist".to_string(),
                album: "Album".to_string(),
                duration: "3:00".to_string(),
                ..Default::default()
            })
            .collect()
    }

    fn long_tracks(count: usize) -> Vec<Track> {
        let mut tracks = tracks(count);
        for track in &mut tracks {
            track.duration = "20:00".to_string();
        }
        tracks
    }

    fn service() -> PlaybackService<MockSink> {
        PlaybackService::new(MockSink::default(), "/tmp/recvrd-test", 50)
    }

    #[tokio::test]
    async fn play_playlist_starts_first_track() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Playing);
        assert_eq!(snapshot.current.unwrap().track_id, "video-0");
        assert_eq!(service.queue_snapshot().current, Some(0));
        assert_eq!(
            service.events.snapshot().playback.status,
            PlaybackStatus::Playing
        );
    }

    #[tokio::test]
    async fn a_local_track_plays_from_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.mp3");
        std::fs::write(&path, b"audio").unwrap();
        let track = Track {
            provider: common_structs::ProviderId::Local,
            track_id: "0123456789abcdef0123456789abcdef".to_string(),
            title: "Song".to_string(),
            author: String::new(),
            album: "Local files".to_string(),
            duration: String::new(),
            source: Some(Box::new(common_structs::TrackSource {
                url: format!("file://{}", path.display()),
                mime: None,
                length: None,
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: None,
            liked: None,
        };
        let mut service = service();

        service.play_playlist(vec![track]).await.unwrap();

        assert_eq!(service.sink.plays.len(), 1);
        assert_eq!(service.sink.plays[0].1, path);
        assert_eq!(service.sink.sources, vec![PlaybackSourceKind::File]);
    }

    #[tokio::test]
    async fn a_local_track_plays_in_offline_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Song.mp3");
        std::fs::write(&path, b"audio").unwrap();
        let track = Track {
            provider: common_structs::ProviderId::Local,
            track_id: "0123456789abcdef0123456789abcdef".to_string(),
            title: "Song".to_string(),
            author: String::new(),
            album: "Local files".to_string(),
            duration: String::new(),
            source: Some(Box::new(common_structs::TrackSource {
                url: format!("file://{}", path.display()),
                mime: None,
                length: None,
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: None,
            liked: None,
        };
        let mut service = service();
        service.set_offline(true).await.unwrap();

        service.play_playlist(vec![track]).await.unwrap();

        assert_eq!(service.sink.plays.len(), 1);
        assert_eq!(service.sink.plays[0].1, path);
    }

    #[tokio::test]
    async fn fills_missing_duration_from_the_sink() {
        let mut service = service();
        service.sink.duration = Some(Duration::from_secs(185));
        let mut playlist = tracks(1);
        playlist[0].duration.clear();
        service.play_playlist(playlist).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().duration, "3:05");
        assert_eq!(service.queue_snapshot().items[0].track.duration, "3:05");
        assert_eq!(
            service.events.snapshot().playback.current.unwrap().duration,
            "3:05"
        );
    }

    #[tokio::test]
    async fn duration_format_includes_hours() {
        assert_eq!(format_duration(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(format_duration(Duration::from_secs(59)), "0:59");
    }

    #[tokio::test]
    async fn pause_resume_and_toggle() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.pause().unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Paused);
        service.resume().unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        service.toggle().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Paused);
    }

    #[tokio::test]
    async fn next_previous_and_stop() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        service.previous_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
    }

    #[tokio::test]
    async fn repeat_all_wraps() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.set_repeat(RepeatMode::All);
        service.next_track().await.unwrap();
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
    }

    #[tokio::test]
    async fn repeat_one_restarts_on_finish() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.set_repeat(RepeatMode::One);
        service.on_track_finished().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
        assert_eq!(service.sink.plays.len(), 2);
    }

    fn formatted_track() -> Track {
        let audio = common_structs::MediaFormat {
            id: "audio".to_string(),
            label: "Audio".to_string(),
            source: TrackSource {
                url: "https://example.com/audio.mp3".to_string(),
                mime: Some("audio/mpeg".to_string()),
                length: Some(10),
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            },
            bitrate: None,
            height: None,
            codecs: None,
        };
        let video = common_structs::MediaFormat {
            id: "video-1080p".to_string(),
            label: "Video".to_string(),
            source: TrackSource {
                url: "https://example.com/video.mp4".to_string(),
                mime: Some("video/mp4".to_string()),
                length: Some(20),
                seekable: true,
                kind: common_structs::MediaKind::Video,
            },
            bitrate: None,
            height: Some(1080),
            codecs: None,
        };
        Track {
            provider: ProviderId::Youtube,
            track_id: "video-0".to_string(),
            title: "Episode".to_string(),
            author: "Host".to_string(),
            album: "Show".to_string(),
            duration: "3:00".to_string(),
            source: Some(Box::new(audio.source.clone())),
            formats: vec![audio, video],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn output_mute_keeps_the_logical_volume() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.set_volume(70).unwrap();
        assert_eq!(service.sink.volume, 70);
        assert!(!service.sink.output_muted);

        service.set_output_muted(true).unwrap();
        assert!(service.output_muted());
        assert!(service.sink.output_muted);
        assert_eq!(service.snapshot().volume, 70);
        assert_eq!(service.sink.volume, 70);

        service.set_volume(80).unwrap();
        assert_eq!(service.snapshot().volume, 80);
        assert_eq!(service.sink.volume, 80);
        assert!(service.sink.output_muted);

        service.set_output_muted(false).unwrap();
        assert!(!service.output_muted());
        assert!(!service.sink.output_muted);
        assert_eq!(service.sink.volume, 80);
    }

    #[tokio::test]
    async fn select_format_keeps_playing_position_and_queue() {
        let mut service = service();
        service
            .play_playlist(vec![formatted_track(), tracks(1)[0].clone()])
            .await
            .unwrap();
        service.seek(Duration::from_secs(42)).unwrap();

        let selected = service
            .select_format("video-1080p", None, None)
            .await
            .unwrap();
        assert_eq!(
            selected.source.as_deref().unwrap().url,
            "https://example.com/video.mp4"
        );
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Playing);
        assert_eq!(snapshot.current.unwrap().formats.len(), 2);
        assert_eq!(service.queue_snapshot().items.len(), 2);
        assert_eq!(service.queue_snapshot().current, Some(0));
        assert!((snapshot.position_secs - 42.0).abs() < 1.0);
        assert_eq!(
            service.sink.plays.len(),
            2,
            "the new format starts without clearing the queue"
        );
        assert!(service.sink.seeks.iter().any(|position| {
            *position >= Duration::from_secs(42) && *position < Duration::from_secs(43)
        }));

        service.on_track_finished().await.unwrap();
        let history = service.history();
        assert_eq!(history.len(), 1);
        assert!((history[0].played_secs - 42.0).abs() < 2.0);
    }

    #[tokio::test]
    async fn select_format_keeps_paused_state_and_position() {
        let mut service = service();
        service
            .play_playlist(vec![formatted_track()])
            .await
            .unwrap();
        service.seek(Duration::from_secs(42)).unwrap();
        service.pause().unwrap();

        service
            .select_format("video-1080p", None, None)
            .await
            .unwrap();
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Paused);
        assert!((snapshot.position_secs - 42.0).abs() < 1.0);
        assert_eq!(
            service.sink.plays.len(),
            1,
            "a paused format switch must not start another source"
        );
        assert!(service.sink.actions.contains(&"pause"));

        service.seek(Duration::from_secs(43)).unwrap();
        service.play().await.unwrap();
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Playing);
        assert!((snapshot.position_secs - 43.0).abs() < 1.0);
        assert_eq!(service.sink.plays.len(), 2);
    }

    #[tokio::test]
    async fn select_format_without_play_pauses_at_the_video_position() {
        let mut service = service();
        service
            .play_playlist(vec![formatted_track()])
            .await
            .unwrap();
        service.seek(Duration::from_secs(42)).unwrap();

        service
            .select_format("video-1080p", Some(Duration::from_secs(42)), Some(false))
            .await
            .unwrap();
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Paused);
        assert!((snapshot.position_secs - 42.0).abs() < 1.0);
        assert_eq!(service.sink.plays.len(), 1);
        assert!(service.sink.actions.contains(&"pause"));

        service.play().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 2);
        assert!(service.sink.seeks.iter().any(|position| {
            *position >= Duration::from_secs(42) && *position < Duration::from_secs(43)
        }));
    }

    #[tokio::test]
    async fn select_format_reuses_the_paused_audio_sink() {
        let mut service = service();
        service
            .play_playlist(vec![formatted_track()])
            .await
            .unwrap();
        service.seek(Duration::from_secs(42)).unwrap();
        service
            .select_format("video-1080p", Some(Duration::from_secs(42)), Some(false))
            .await
            .unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Paused);
        assert_eq!(service.sink.plays.len(), 1);

        service
            .select_format("audio", Some(Duration::from_secs(50)), Some(true))
            .await
            .unwrap();
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Playing);
        assert!((snapshot.position_secs - 50.0).abs() < 1.0);
        assert_eq!(
            service.sink.plays.len(),
            1,
            "switching back to audio must reuse the paused stream"
        );
        assert!(service.sink.actions.contains(&"resume"));
        assert!(service.sink.seeks.iter().any(|position| {
            *position >= Duration::from_secs(50) && *position < Duration::from_secs(51)
        }));
    }

    #[tokio::test]
    async fn select_format_rejects_unknown_formats_without_changing_source() {
        let mut service = service();
        service
            .play_playlist(vec![formatted_track()])
            .await
            .unwrap();
        let source = service.queue_snapshot().items[0].track.source.clone();

        let result = service.select_format("missing", None, None).await;
        assert!(matches!(result, Err(PlaybackError::UnknownFormat(id)) if id == "missing"));
        assert_eq!(service.queue_snapshot().items[0].track.source, source);
    }

    #[tokio::test]
    async fn prepare_track_sets_the_current_track_paused() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.seek(Duration::from_secs(45)).unwrap();
        let track = formatted_track();

        service.prepare_track(track.clone()).unwrap();
        let snapshot = service.snapshot();
        assert_eq!(snapshot.status, PlaybackStatus::Paused);
        assert_eq!(snapshot.current.unwrap().track_id, track.track_id);
        assert_eq!(snapshot.position_secs, 0.0);
        assert_eq!(service.queue_snapshot().current, Some(1));
        assert_eq!(service.history().len(), 1);

        service
            .select_format("audio", Some(Duration::from_secs(12)), Some(true))
            .await
            .unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert!((service.snapshot().position_secs - 12.0).abs() < 1.0);
    }

    #[tokio::test]
    async fn finish_advances_without_repeat() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.on_track_finished().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
    }

    #[tokio::test]
    async fn finished_track_is_recorded() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(45)).unwrap();
        service.on_track_finished().await.unwrap();

        let history = service.history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].track_id, "video-0");
        assert_eq!(history[0].title, "Track 0");
        assert_eq!(history[0].author, "Artist");
        assert!(history[0].completed);
        assert!(history[0].started_at > 0);
        assert!((history[0].played_secs - 45.0).abs() < 1.0);
    }

    #[tokio::test]
    async fn short_play_is_not_recorded() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(10)).unwrap();
        service.on_track_finished().await.unwrap();

        assert!(service.history().is_empty());
    }

    #[tokio::test]
    async fn skipped_track_is_recorded_when_past_threshold() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(45)).unwrap();
        service.next_track().await.unwrap();

        let history = service.history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].track_id, "video-0");
        assert!(!history[0].completed);
        assert!((history[0].played_secs - 45.0).abs() < 1.0);
    }

    #[tokio::test]
    async fn skipped_track_below_threshold_is_not_recorded() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(10)).unwrap();
        service.next_track().await.unwrap();

        assert!(service.history().is_empty());
    }

    #[tokio::test]
    async fn stop_records_an_abandoned_play() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(45)).unwrap();
        service.stop();

        let history = service.history();
        assert_eq!(history.len(), 1);
        assert!(!history[0].completed);
    }

    #[tokio::test]
    async fn stream_error_restart_keeps_one_play() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(30));
        service.sink.stream_error = true;
        service.tick().await.unwrap();
        assert_eq!(service.sink.plays.len(), 2);

        service.seek(Duration::from_secs(45)).unwrap();
        service.on_track_finished().await.unwrap();

        let history = service.history();
        assert_eq!(history.len(), 1);
        assert!(history[0].completed);
        assert!((history[0].played_secs - 45.0).abs() < 1.0);
    }

    #[tokio::test]
    async fn repeat_one_records_each_completed_play() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.set_repeat(RepeatMode::One);
        service.seek(Duration::from_secs(45)).unwrap();
        service.on_track_finished().await.unwrap();
        service.seek(Duration::from_secs(45)).unwrap();
        service.on_track_finished().await.unwrap();

        let history = service.history();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|entry| entry.completed));
        assert!(history.iter().all(|entry| entry.track_id == "video-0"));
    }

    #[tokio::test]
    async fn history_survives_a_new_service() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut first = service();
        first.set_history_path(&path);
        first.play_playlist(tracks(2)).await.unwrap();
        first.seek(Duration::from_secs(45)).unwrap();
        first.on_track_finished().await.unwrap();
        assert!(path.exists());

        let mut restarted = service();
        restarted.set_history_path(&path);
        let history = restarted.history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].track_id, "video-0");
        assert!(history[0].completed);
    }

    #[tokio::test]
    async fn stream_error_restarts_the_current_track() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(30));
        service.sink.stream_error = true;

        service.tick().await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
        assert_eq!(service.sink.plays.len(), 2);
        assert!(service.sink.actions.contains(&"seek"));
        let position = service.current_position().as_secs_f64();
        assert!((position - 30.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn stream_error_retries_the_restart_on_a_later_tick() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(12));
        service.sink.stream_error = true;
        service.sink.play_failures = 1;

        service.tick().await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert!(service.restart_pending.is_some());

        service.restart_at = Some(Instant::now() - Duration::from_secs(1));
        service.tick().await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
        assert!(service.restart_pending.is_none());
        assert_eq!(service.sink.plays.len(), 2);
        assert!(service.sink.actions.contains(&"seek"));
        let position = service.current_position().as_secs_f64();
        assert!((position - 12.0).abs() < 0.1);
        assert_eq!(service.restart_delay, STREAM_RESTART_RETRY);
    }

    #[tokio::test]
    async fn restart_retry_backs_off() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.sink.stream_error = true;
        service.sink.play_failures = 2;

        service.tick().await.unwrap();
        assert_eq!(service.restart_delay, Duration::from_secs(10));

        service.restart_at = Some(Instant::now() - Duration::from_secs(1));
        service.tick().await.unwrap();
        assert_eq!(service.restart_delay, Duration::from_secs(20));
    }

    #[tokio::test]
    async fn pause_clears_a_pending_restart() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(12));
        service.sink.stream_error = true;
        service.sink.play_failures = 1;
        service.tick().await.unwrap();
        assert!(service.restart_pending.is_some());

        service
            .handle_command(PlaybackCommand::Pause)
            .await
            .unwrap();
        assert!(service.restart_pending.is_none());

        service.restart_at = Some(Instant::now() - Duration::from_secs(1));
        service.tick().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
    }

    #[tokio::test]
    async fn seek_updates_a_pending_restart() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(12));
        service.sink.stream_error = true;
        service.sink.play_failures = 1;
        service.tick().await.unwrap();
        assert_eq!(service.restart_pending, Some(Duration::from_secs(12)));

        service
            .handle_command(PlaybackCommand::Seek(Duration::from_secs(20)))
            .await
            .unwrap();
        assert_eq!(service.restart_pending, Some(Duration::from_secs(20)));

        service.restart_at = Some(Instant::now() - Duration::from_secs(1));
        service.tick().await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        let position = service.current_position().as_secs_f64();
        assert!((position - 20.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn seek_past_the_end_clamps_a_pending_restart() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(12));
        service.sink.stream_error = true;
        service.sink.play_failures = 1;
        service.tick().await.unwrap();

        service
            .handle_command(PlaybackCommand::Seek(Duration::from_secs(999)))
            .await
            .unwrap();
        assert_eq!(service.restart_pending, Some(Duration::from_secs(180)));

        service
            .handle_command(PlaybackCommand::SeekBy(999.0))
            .await
            .unwrap();
        assert_eq!(service.restart_pending, Some(Duration::from_secs(180)));
    }

    #[tokio::test]
    async fn a_wait_for_download_keeps_a_pending_restart() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.sink.position = Some(Duration::from_secs(8));
        service.sink.stream_error = true;
        service.wait_for_downloads = true;

        service.tick().await.unwrap();

        assert!(service.pending_start);
        assert_eq!(service.restart_pending, Some(Duration::from_secs(8)));

        service.wait_for_downloads = false;
        service
            .set_download_status(
                &TrackKey::youtube("video-0"),
                MusicDownloadStatus::Downloaded,
            )
            .await;

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert!(service.restart_pending.is_none());
        let position = service.current_position().as_secs_f64();
        assert!((position - 8.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn shuffle_preserves_current_and_restores() {
        let mut service = service();
        service.play_playlist(tracks(6)).await.unwrap();
        service.play_index(2).await.unwrap();
        let current = service.snapshot().current.unwrap().track_id;
        let original: Vec<_> = service
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        service.set_shuffle_with_seed(true, 42);
        assert_eq!(service.snapshot().current.unwrap().track_id, current);
        let shuffled: Vec<_> = service
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        assert_ne!(original, shuffled);
        service.set_shuffle(false);
        let restored: Vec<_> = service
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        assert_eq!(original, restored);
    }

    #[tokio::test]
    async fn shuffle_survives_save_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let mut first = service();
        first.play_playlist(tracks(6)).await.unwrap();
        let original: Vec<_> = first
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        first.set_shuffle_with_seed(true, 42);
        let shuffled: Vec<_> = first
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        assert_ne!(original, shuffled);
        first.save_state(&path).unwrap();

        let mut restored = service();
        restored.load_state(&path).unwrap();
        let loaded: Vec<_> = restored
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        assert_eq!(loaded, shuffled);
        restored.set_shuffle(false);
        let unshuffled: Vec<_> = restored
            .queue_snapshot()
            .items
            .iter()
            .map(|item| item.track.track_id.clone())
            .collect();
        assert_eq!(unshuffled, original);
    }

    #[tokio::test]
    async fn download_failure_skips_current() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service
            .on_download_failed(&TrackKey::youtube("video-0"))
            .await;
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
    }

    fn offline_service(cache: &Path) -> PlaybackService<MockSink> {
        PlaybackService::new(MockSink::default(), cache, 50)
    }

    fn cache_track(cache: &Path, track_id: &str) {
        std::fs::create_dir_all(cache.join("downloads/youtube")).unwrap();
        std::fs::write(
            cache.join(format!("downloads/youtube/{track_id}.mp4")),
            b"audio",
        )
        .unwrap();
    }

    /// Tracks with valid 11-character YouTube ids, so the offline
    /// cached check accepts them.
    fn offline_tracks(count: usize) -> Vec<Track> {
        (0..count)
            .map(|index| Track {
                provider: common_structs::ProviderId::Youtube,
                track_id: format!("{index:011}"),
                title: format!("Track {index}"),
                author: "Artist".to_string(),
                album: "Album".to_string(),
                duration: "3:00".to_string(),
                ..Default::default()
            })
            .collect()
    }

    #[tokio::test]
    async fn offline_next_skips_uncached_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        cache_track(dir.path(), "00000000002");
        service.play_playlist(offline_tracks(3)).await.unwrap();
        service.set_offline(true).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");

        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000002");
        assert_eq!(service.sink.plays.len(), 2);

        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert_eq!(service.sink.plays.len(), 2);
    }

    #[tokio::test]
    async fn offline_previous_skips_uncached_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        cache_track(dir.path(), "00000000002");
        service.play_playlist(offline_tracks(3)).await.unwrap();
        service.set_offline(true).await.unwrap();
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000002");

        service.previous_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
    }

    #[tokio::test]
    async fn offline_repeat_all_wraps_to_cached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        cache_track(dir.path(), "00000000002");
        service.play_playlist(offline_tracks(3)).await.unwrap();
        service.set_repeat(RepeatMode::All);
        service.set_offline(true).await.unwrap();
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000002");

        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
    }

    #[tokio::test]
    async fn offline_repeat_all_restarts_the_only_cached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_repeat(RepeatMode::All);
        service.set_offline(true).await.unwrap();
        assert_eq!(service.sink.plays.len(), 1);

        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 2);
    }

    #[tokio::test]
    async fn offline_previous_at_the_first_track_restarts_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_offline(true).await.unwrap();
        assert_eq!(service.sink.plays.len(), 1);

        service.previous_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 2);
    }

    #[tokio::test]
    async fn offline_flip_on_skips_uncached_current() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000001");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");

        service.set_offline(true).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000001");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 2);
    }

    #[tokio::test]
    async fn offline_flip_on_with_no_cached_track_stops() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_offline(true).await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert_eq!(service.sink.plays.len(), 1);
        assert!(service.sink.actions.contains(&"stop"));
    }

    #[tokio::test]
    async fn offline_flip_on_keeps_cached_current_playing() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_offline(true).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 1);
    }

    #[tokio::test]
    async fn offline_repeat_one_does_not_loop_on_uncached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_repeat(RepeatMode::One);
        service.set_offline(true).await.unwrap();
        assert_eq!(service.sink.plays.len(), 1);

        std::fs::remove_file(dir.path().join("downloads/youtube/00000000000.mp4")).unwrap();
        service.on_track_finished().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert_eq!(service.sink.plays.len(), 1);

        service.on_track_finished().await.unwrap();
        assert_eq!(service.sink.plays.len(), 1);
    }

    #[tokio::test]
    async fn offline_repeat_one_restarts_cached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_repeat(RepeatMode::One);
        service.set_offline(true).await.unwrap();
        service.on_track_finished().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
        assert_eq!(service.sink.plays.len(), 2);
    }

    #[tokio::test]
    async fn offline_play_index_rejects_uncached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_offline(true).await.unwrap();
        assert!(matches!(
            service.play_index(1).await,
            Err(PlaybackError::NotCached)
        ));
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000000");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
    }

    #[tokio::test]
    async fn offline_play_track_rejects_uncached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        service.set_offline(true).await.unwrap();
        assert!(matches!(
            service.play_track(offline_tracks(1).remove(0)).await,
            Err(PlaybackError::NotCached)
        ));
        assert!(service.queue_snapshot().items.is_empty());
    }

    #[tokio::test]
    async fn offline_play_playlist_starts_at_first_cached_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000001");
        service.set_offline(true).await.unwrap();
        service.play_playlist(offline_tracks(3)).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000001");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
    }

    #[tokio::test]
    async fn offline_all_uncached_queue_stops() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        service.set_offline(true).await.unwrap();
        service.play_playlist(offline_tracks(2)).await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert!(service.sink.plays.is_empty());
    }

    #[tokio::test]
    async fn offline_off_restores_normal_advance() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = offline_service(dir.path());
        cache_track(dir.path(), "00000000000");
        service.play_playlist(offline_tracks(2)).await.unwrap();
        service.set_offline(true).await.unwrap();
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);

        service.set_offline(false).await.unwrap();
        assert!(!service.is_offline());
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000001");
        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
    }

    #[tokio::test]
    async fn set_offline_command_flips_the_switch() {
        let mut service = service();
        let (_, mut events) = service.events().subscribe();
        service
            .handle_command(PlaybackCommand::SetOffline(true))
            .await
            .unwrap();
        assert!(service.is_offline());
        assert!(matches!(
            events.try_recv().unwrap().event,
            CoreEvent::Offline { enabled: true }
        ));
        service
            .handle_command(PlaybackCommand::SetOffline(false))
            .await
            .unwrap();
        assert!(!service.is_offline());
    }

    #[tokio::test]
    async fn remove_current_starts_next_or_stops() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.remove(0).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
        service.remove(0).await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
    }

    #[tokio::test]
    async fn volume_is_clamped_and_applied() {
        let mut service = service();
        service.set_volume(150).unwrap();
        assert_eq!(service.snapshot().volume, 100);
        assert_eq!(service.sink.volume, 100);
    }

    #[tokio::test]
    async fn new_uses_initial_volume() {
        let service = PlaybackService::new(MockSink::default(), "/tmp/recvrd-test", 75);
        assert_eq!(service.snapshot().volume, 75);
    }

    #[tokio::test]
    async fn new_clamps_initial_volume() {
        let service = PlaybackService::new(MockSink::default(), "/tmp/recvrd-test", 150);
        assert_eq!(service.snapshot().volume, 100);
    }

    #[tokio::test]
    async fn download_status_is_published_without_a_queue_snapshot() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        let (_, mut events) = service.events().subscribe();
        service
            .set_download_status(
                &TrackKey::youtube("video-0"),
                MusicDownloadStatus::Downloaded,
            )
            .await;
        let event = events.try_recv().unwrap();
        assert!(matches!(event.event, CoreEvent::DownloadStatus { .. }));
        assert!(
            events.try_recv().is_err(),
            "download progress must not publish a full queue snapshot"
        );
        assert_eq!(
            service.queue_snapshot().items[0].download,
            MusicDownloadStatus::Downloaded
        );
    }

    #[tokio::test]
    async fn download_status_skips_unchanged_updates() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service
            .set_download_status(
                &TrackKey::youtube("video-0"),
                MusicDownloadStatus::Downloading(50),
            )
            .await;
        let (_, mut events) = service.events().subscribe();
        service
            .set_download_status(
                &TrackKey::youtube("video-0"),
                MusicDownloadStatus::Downloading(50),
            )
            .await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn download_window_is_bounded_to_current_and_next() {
        let mut service = service();
        service.play_playlist(tracks(5)).await.unwrap();
        assert_eq!(
            service
                .download_window(2)
                .into_iter()
                .map(|track| track.track_id)
                .collect::<Vec<_>>(),
            vec!["video-0", "video-1"]
        );
        service.stop();
        assert!(service.download_window(2).is_empty());
    }

    #[tokio::test]
    async fn empty_queue_is_safe() {
        let mut service = service();
        service.next_track().await.unwrap();
        service.previous_track().await.unwrap();
        service.on_track_finished().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert!(service.snapshot().current.is_none());
    }

    #[tokio::test]
    async fn tick_advances_when_sink_is_finished() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.sink.finished = true;
        service.tick().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
    }

    #[tokio::test]
    async fn dispatch_command_controls_service() {
        let mut service = service();
        service
            .handle_command(PlaybackCommand::PlayPlaylist(tracks(2)))
            .await
            .unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
        service
            .handle_command(PlaybackCommand::Pause)
            .await
            .unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Paused);
        service
            .handle_command(PlaybackCommand::SetVolume(70))
            .await
            .unwrap();
        assert_eq!(service.snapshot().volume, 70);
        service.handle_command(PlaybackCommand::Next).await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
    }

    #[tokio::test]
    async fn seek_by_rejects_non_finite_deltas() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        assert!(matches!(
            service
                .handle_command(PlaybackCommand::SeekBy(f64::INFINITY))
                .await,
            Err(PlaybackError::InvalidPosition)
        ));
        assert!(matches!(
            service
                .handle_command(PlaybackCommand::SeekBy(f64::NAN))
                .await,
            Err(PlaybackError::InvalidPosition)
        ));
        assert!(matches!(
            service.handle_command(PlaybackCommand::SeekBy(1e300)).await,
            Err(PlaybackError::InvalidPosition)
        ));
        service
            .handle_command(PlaybackCommand::SeekBy(5.0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn restore_clamps_overflowing_position_to_zero() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        let mut state = service.persisted_state();
        state.position_secs = 1e300;
        service.restore_state(&state).unwrap();
        assert_eq!(service.snapshot().position_secs, 0.0);
    }

    #[tokio::test]
    async fn persists_and_restores_queue_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut source = service();
        source.play_playlist(tracks(3)).await.unwrap();
        source.play_index(1).await.unwrap();
        source.set_volume(80).unwrap();
        source.set_repeat(RepeatMode::All);
        source.set_shuffle_with_seed(true, 42);
        source.seek(Duration::from_secs(12)).unwrap();

        let expected = source.queue_snapshot();
        source.save_state(&path).unwrap();

        let mut restored = service();
        restored.load_state(&path).unwrap();
        let queue = restored.queue_snapshot();
        assert_eq!(queue.items, expected.items);
        assert_eq!(queue.current, expected.current);
        assert_eq!(queue.repeat, RepeatMode::All);
        assert!(queue.shuffle);
        assert_eq!(restored.snapshot().volume, 80);
        assert_eq!(restored.snapshot().repeat, RepeatMode::All);
        assert!(restored.snapshot().shuffle);
        let restored_position = restored.snapshot().position_secs;
        assert!(
            (restored_position - 12.0).abs() < 0.5,
            "position was {restored_position}"
        );
        assert_eq!(restored.snapshot().status, PlaybackStatus::Stopped);
    }

    #[tokio::test]
    async fn restore_resumes_at_the_saved_position_when_play_is_pressed() {
        let mut service = service();
        let state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 12.0,
            positions: TrackPositions::default(),
        };
        service.restore_state(&state).unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);

        // A tick must not start playback on its own. Resume is manual.
        service.tick().await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert!(service.sink.plays.is_empty());

        service.play().await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 1);
        assert!(service.sink.actions.contains(&"seek"));
        assert!(service.resume_pending.is_none());
        let position = service.current_position().as_secs_f64();
        assert!((position - 12.0).abs() < 0.5, "position was {position}");
    }

    #[tokio::test]
    async fn a_seek_before_the_first_start_moves_the_resume_position() {
        let mut service = service();
        let state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 12.0,
            positions: TrackPositions::default(),
        };
        service.restore_state(&state).unwrap();

        service
            .handle_command(PlaybackCommand::Seek(Duration::from_secs(30)))
            .await
            .unwrap();
        service.play().await.unwrap();

        assert!(service.sink.actions.contains(&"seek"));
        let position = service.current_position().as_secs_f64();
        assert!((position - 30.0).abs() < 0.5, "position was {position}");
    }

    #[tokio::test]
    async fn pause_while_stopped_keeps_the_resume_position() {
        let mut service = service();
        let state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 12.0,
            positions: TrackPositions::default(),
        };
        service.restore_state(&state).unwrap();

        // MPRIS Pause reaches handle_command, unlike the REST pause
        // route, which calls pause directly.
        service
            .handle_command(PlaybackCommand::Pause)
            .await
            .unwrap();
        assert_eq!(service.resume_pending, Some(Duration::from_secs(12)));

        service.play().await.unwrap();

        assert!(service.sink.actions.contains(&"seek"));
        let position = service.current_position().as_secs_f64();
        assert!((position - 12.0).abs() < 0.5, "position was {position}");
    }

    #[tokio::test]
    async fn a_seek_by_before_the_first_start_moves_the_resume_position() {
        // The track lasts 3:00. A delta of 18 seconds moves the
        // resume position from 12 to 30 seconds. A large delta
        // clamps it to the track duration, and a large negative
        // delta clamps it to zero.
        for (delta, expected, seeks) in [
            (18.0, 30.0, true),
            (999.0, 180.0, true),
            (-30.0, 0.0, false),
        ] {
            let mut service = service();
            let state = PersistedState {
                version: STATE_VERSION,
                tracks: tracks(1),
                original_tracks: Vec::new(),
                current: Some(0),
                repeat: RepeatMode::Off,
                shuffle: false,
                volume: 50,
                position_secs: 12.0,
                positions: TrackPositions::default(),
            };
            service.restore_state(&state).unwrap();

            service
                .handle_command(PlaybackCommand::SeekBy(delta))
                .await
                .unwrap();
            assert_eq!(
                service.resume_pending,
                Some(Duration::from_secs_f64(expected))
            );

            service.play().await.unwrap();

            assert_eq!(service.sink.actions.contains(&"seek"), seeks);
            let position = service.current_position().as_secs_f64();
            assert!((position - expected).abs() < 0.5, "position was {position}");
        }
    }

    #[tokio::test]
    async fn a_pending_resume_position_waits_for_a_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::new(MockSink::default(), dir.path(), 50);
        service.set_wait_for_downloads(true);
        let state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 12.0,
            positions: TrackPositions::default(),
        };
        service.restore_state(&state).unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);

        service.play().await.unwrap();

        // The track is not cached yet, so playback waits for the
        // download instead of starting.
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert!(service.pending_start);
        assert_eq!(
            service.pending_download_track().map(|track| track.track_id),
            Some("video-0".to_string())
        );
        assert!(service.sink.plays.is_empty());
        assert_eq!(service.resume_pending, Some(Duration::from_secs(12)));

        std::fs::create_dir_all(dir.path().join("downloads/youtube")).unwrap();
        std::fs::write(dir.path().join("downloads/youtube/video-0.mp4"), b"audio").unwrap();
        service
            .set_download_status(
                &TrackKey::youtube("video-0"),
                MusicDownloadStatus::Downloaded,
            )
            .await;

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 1);
        assert!(service.sink.actions.contains(&"seek"));
        assert!(service.resume_pending.is_none());
        let position = service.current_position().as_secs_f64();
        assert!((position - 12.0).abs() < 0.5, "position was {position}");
    }

    #[tokio::test]
    async fn restore_near_the_end_of_the_track_starts_from_zero() {
        // The track lasts 3:00. A position of 179 seconds is within
        // the end margin, and 999 seconds is past the end.
        for position_secs in [179.0, 999.0] {
            let mut service = service();
            let state = PersistedState {
                version: STATE_VERSION,
                tracks: tracks(1),
                original_tracks: Vec::new(),
                current: Some(0),
                repeat: RepeatMode::Off,
                shuffle: false,
                volume: 50,
                position_secs,
                positions: TrackPositions::default(),
            };
            service.restore_state(&state).unwrap();
            assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);

            service.toggle().await.unwrap();

            assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
            assert!(!service.sink.actions.contains(&"seek"));
            let position = service.current_position().as_secs_f64();
            assert!(position < 0.5, "position was {position}");
        }
    }

    #[tokio::test]
    async fn restore_with_a_failed_seek_starts_from_zero() {
        let mut service = service();
        service.sink.seek_fails = true;
        let state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 12.0,
            positions: TrackPositions::default(),
        };
        service.restore_state(&state).unwrap();

        service.toggle().await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert!(service.sink.actions.contains(&"seek"));
        let position = service.current_position().as_secs_f64();
        assert!(position < 0.5, "position was {position}");
    }

    #[tokio::test]
    async fn switching_tracks_resumes_each_saved_position() {
        let mut service = service();
        service.play_playlist(long_tracks(3)).await.unwrap();
        service.seek(Duration::from_secs(600)).unwrap();
        service.next_track().await.unwrap();
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");

        service.previous_track().await.unwrap();

        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
        let position = service.current_position().as_secs_f64();
        assert!((position - 600.0).abs() < 0.5, "position was {position}");
        assert!(
            service
                .sink
                .seeks
                .iter()
                .any(|seek| (seek.as_secs_f64() - 600.0).abs() < 0.5)
        );
    }

    #[tokio::test]
    async fn positions_survive_save_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let mut source = service();
        source.play_playlist(long_tracks(3)).await.unwrap();
        source.seek(Duration::from_secs(600)).unwrap();
        source.next_track().await.unwrap();
        source.seek(Duration::from_secs(120)).unwrap();
        source.save_state(&path).unwrap();

        let mut restored = service();
        restored.load_state(&path).unwrap();
        restored.previous_track().await.unwrap();

        assert_eq!(restored.snapshot().current.unwrap().track_id, "video-0");
        let position = restored.current_position().as_secs_f64();
        assert!((position - 600.0).abs() < 0.5, "position was {position}");
    }

    #[tokio::test]
    async fn pause_and_seek_update_the_stored_position() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        let key = TrackKey::youtube("video-0");

        service.seek(Duration::from_secs(30)).unwrap();
        let stored = service.positions.get(&key).unwrap();
        assert!((stored.as_secs_f64() - 30.0).abs() < 0.1);

        service.pause().unwrap();
        let stored = service.persisted_state().positions.get(&key).unwrap();
        assert!((stored.as_secs_f64() - 30.0).abs() < 0.1);
    }

    #[tokio::test]
    async fn the_restored_current_position_wins_over_the_map() {
        let mut service = service();
        let key = TrackKey::youtube("video-0");
        let mut state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 12.0,
            positions: TrackPositions::default(),
        };
        state.positions.set(&key, Duration::from_secs(90), 1);
        service.restore_state(&state).unwrap();

        assert_eq!(service.positions.get(&key), Some(Duration::from_secs(12)));
        service.play().await.unwrap();

        let position = service.current_position().as_secs_f64();
        assert!((position - 12.0).abs() < 0.5, "position was {position}");
        assert!(
            service
                .sink
                .seeks
                .iter()
                .any(|seek| (seek.as_secs_f64() - 12.0).abs() < 0.5)
        );
    }

    #[tokio::test]
    async fn map_positions_clamp_and_clear_near_the_end() {
        for (stored, expected) in [(170u64, 170u64), (179, 0), (500, 0)] {
            let mut service = service();
            service.play_playlist(tracks(2)).await.unwrap();
            service.next_track().await.unwrap();
            service.positions.set(
                &TrackKey::youtube("video-0"),
                Duration::from_secs(stored),
                1,
            );

            service.previous_track().await.unwrap();

            let position = service.current_position().as_secs_f64();
            assert!(
                (position - expected as f64).abs() < 0.5,
                "stored {stored} gave position {position}"
            );
            assert!(
                !service
                    .sink
                    .seeks
                    .iter()
                    .any(|seek| seek.as_secs_f64() > 180.0),
                "stored {stored} seeked past the duration"
            );
        }
    }

    #[tokio::test]
    async fn a_non_seekable_stream_starts_from_zero() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir.path(),
            50,
            mode_settings(PlaybackMode::Stream),
            Arc::new(NonSeekableStreams),
        );
        let mut stream = stream_track();
        stream.source.as_mut().unwrap().seekable = false;
        let tracks = vec![tracks(1).remove(0), stream];
        let key = tracks[1].key();
        let (sync_tx, mut sync_rx) = tokio::sync::mpsc::channel(16);
        service.set_position_sync(sync_tx);
        let mut state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks.clone(),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 0.0,
            positions: TrackPositions::default(),
        };
        state.positions.set(&key, Duration::from_secs(12), 1);
        service.restore_state(&state).unwrap();

        service.next_track().await.unwrap();

        assert_eq!(service.snapshot().current.unwrap().track_id, "YvIRJrjZVe");
        let position = service.current_position().as_secs_f64();
        assert!(position < 0.5, "position was {position}");
        assert!(!service.sink.seeks.contains(&Duration::from_secs(12)));
        assert!(!service.positions.contains(&key));
        assert!(
            service.current_play.is_some(),
            "a non-seekable stream must record its play"
        );
        let events = drain_sync(&mut sync_rx);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, PositionSyncEvent::Read { key: k, .. } if *k == key)),
            "a non-seekable stream must emit a Read, got {events:?}"
        );
    }

    #[tokio::test]
    async fn finishing_a_track_prunes_its_position() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(30)).unwrap();
        let key = TrackKey::youtube("video-0");

        service.on_track_finished().await.unwrap();

        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
        assert!(!service.positions.contains(&key));
    }

    #[tokio::test]
    async fn removing_a_track_prunes_its_position() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(30)).unwrap();
        let key = TrackKey::youtube("video-0");

        service.remove(0).await.unwrap();

        assert_eq!(service.snapshot().current.unwrap().track_id, "video-1");
        assert!(!service.positions.contains(&key));
    }

    #[tokio::test]
    async fn clearing_the_queue_clears_positions() {
        let mut service = service();
        service.play_playlist(tracks(2)).await.unwrap();
        service.seek(Duration::from_secs(30)).unwrap();

        service.clear().unwrap();

        assert!(service.positions.is_empty());
    }

    #[tokio::test]
    async fn offline_resumes_a_cached_track_from_the_position_map() {
        let dir = tempfile::tempdir().unwrap();
        cache_track(dir.path(), "00000000001");
        let mut service = offline_service(dir.path());
        let tracks = offline_tracks(2);
        let mut state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks.clone(),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::Off,
            shuffle: false,
            volume: 50,
            position_secs: 0.0,
            positions: TrackPositions::default(),
        };
        let key = TrackKey::youtube("00000000001");
        state.positions.set(&key, Duration::from_secs(30), 1);
        service.restore_state(&state).unwrap();
        service.set_offline(true).await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.snapshot().current.unwrap().track_id, "00000000001");
        let position = service.current_position().as_secs_f64();
        assert!((position - 30.0).abs() < 0.5, "position was {position}");
        assert!(service.sink.seeks.contains(&Duration::from_secs(30)));

        let uncached = offline_tracks(2).remove(0);
        assert!(matches!(
            service.play_track(uncached).await,
            Err(PlaybackError::NotCached)
        ));
    }

    #[tokio::test]
    async fn playback_position_advances_and_freezes_on_pause() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let advanced = service.current_position();
        assert!(advanced >= Duration::from_millis(20), "{advanced:?}");

        service.pause().unwrap();
        let frozen = service.snapshot().position_secs;
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(service.current_position().as_secs_f64(), frozen);

        service.resume().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(service.current_position() > Duration::from_secs_f64(frozen));
    }

    #[tokio::test]
    async fn wait_for_downloads_starts_when_file_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::new(MockSink::default(), dir.path(), 50);
        service.set_wait_for_downloads(true);
        service.play_playlist(tracks(1)).await.unwrap();

        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert_eq!(service.snapshot().current.unwrap().track_id, "video-0");
        assert!(service.sink.plays.is_empty());

        std::fs::create_dir_all(dir.path().join("downloads/youtube")).unwrap();
        std::fs::write(dir.path().join("downloads/youtube/video-0.mp4"), b"audio").unwrap();
        service
            .set_download_status(
                &TrackKey::youtube("video-0"),
                MusicDownloadStatus::Downloaded,
            )
            .await;

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.plays.len(), 1);
        assert_eq!(service.sink.plays[0].0, "video-0");
    }

    #[tokio::test]
    async fn restore_applies_volume_to_the_sink() {
        let mut service = service();
        let state = PersistedState {
            version: STATE_VERSION,
            tracks: tracks(1),
            original_tracks: Vec::new(),
            current: Some(0),
            repeat: RepeatMode::All,
            shuffle: false,
            volume: 80,
            position_secs: 7.5,
            positions: TrackPositions::default(),
        };
        service.restore_state(&state).unwrap();

        assert_eq!(service.snapshot().volume, 80);
        assert_eq!(service.sink.volume, 80);
        assert_eq!(service.snapshot().position_secs, 7.5);
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
    }

    struct MockStreams;

    #[async_trait]
    impl StreamFactory for MockStreams {
        async fn open(&self, _source: &TrackSource) -> Result<StreamReader, String> {
            Ok(StreamReader {
                reader: Box::new(std::io::Cursor::new(vec![0u8; 16])),
                mime: Some("audio/mpeg".to_string()),
                length: Some(16),
                seekable: true,
            })
        }
    }

    struct NonSeekableStreams;

    #[async_trait]
    impl StreamFactory for NonSeekableStreams {
        async fn open(&self, _source: &TrackSource) -> Result<StreamReader, String> {
            Ok(StreamReader {
                reader: Box::new(std::io::Cursor::new(vec![0u8; 16])),
                mime: Some("audio/mpeg".to_string()),
                length: Some(16),
                seekable: false,
            })
        }
    }

    struct FailingStreams;

    #[async_trait]
    impl StreamFactory for FailingStreams {
        async fn open(&self, _source: &TrackSource) -> Result<StreamReader, String> {
            Err("stream failed".to_string())
        }
    }

    fn stream_track() -> Track {
        Track {
            provider: common_structs::ProviderId::Podverse,
            track_id: "YvIRJrjZVe".to_string(),
            title: "Stream".to_string(),
            author: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:00".to_string(),
            source: Some(Box::new(TrackSource {
                url: "https://example.com/stream.mp3".to_string(),
                mime: Some("audio/mpeg".to_string()),
                length: Some(16),
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: None,
            liked: None,
        }
    }

    fn mode_settings(mode: PlaybackMode) -> Arc<PlaybackSettingsStore> {
        let dir = tempfile::Builder::new()
            .prefix("recvrd-settings-")
            .tempdir()
            .unwrap()
            .keep();
        let store = PlaybackSettingsStore::load(dir.join("settings.toml"));
        store
            .set_mode(common_structs::ProviderId::Podverse, mode)
            .unwrap();
        Arc::new(store)
    }

    #[tokio::test]
    async fn stream_mode_uses_the_stream_reader() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir.path(),
            50,
            mode_settings(PlaybackMode::Stream),
            Arc::new(MockStreams),
        );
        service.play_playlist(vec![stream_track()]).await.unwrap();

        assert_eq!(service.sink.sources, vec![PlaybackSourceKind::Stream]);
        assert_eq!(
            service.snapshot().source_kind,
            Some(PlaybackSourceKind::Stream)
        );
    }

    struct MockResolver;

    #[async_trait]
    impl SourceResolver for MockResolver {
        async fn resolve(&self, track: &Track) -> Result<Option<TrackSource>, String> {
            if track.provider != common_structs::ProviderId::Tidal {
                return Ok(None);
            }
            Ok(Some(TrackSource {
                url: "https://example.com/fresh.flac".to_string(),
                mime: Some("audio/flac".to_string()),
                length: None,
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            }))
        }
    }

    fn tidal_track() -> Track {
        Track {
            provider: common_structs::ProviderId::Tidal,
            track_id: "123".to_string(),
            title: "Song".to_string(),
            author: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:00".to_string(),
            source: None,
            formats: Vec::new(),
            metadata: None,
            liked: None,
        }
    }

    fn tidal_service(dir: &Path) -> PlaybackService<MockSink> {
        let settings = PlaybackSettingsStore::load(dir.join("settings.toml"));
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir,
            50,
            Arc::new(settings),
            Arc::new(MockStreams),
        );
        service.set_source_resolver(Arc::new(MockResolver));
        service
    }

    #[tokio::test]
    async fn a_tidal_track_resolves_its_source_at_play_time() {
        let dir = tempfile::tempdir().unwrap();
        // A cache file never plays for TIDAL.
        std::fs::create_dir_all(dir.path().join("downloads/tidal")).unwrap();
        std::fs::write(dir.path().join("downloads/tidal/123.flac"), b"audio").unwrap();
        let mut service = tidal_service(dir.path());
        service.play_playlist(vec![tidal_track()]).await.unwrap();
        assert_eq!(service.sink.sources, vec![PlaybackSourceKind::Stream]);
        // The queue track keeps no source.
        assert!(service.queue_snapshot().items[0].track.source.is_none());
    }

    #[tokio::test]
    async fn a_tidal_track_does_not_play_offline() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = tidal_service(dir.path());
        service.set_offline(true).await.unwrap();
        let result = service.play_playlist(vec![tidal_track()]).await;
        assert!(result.is_err() || service.sink.plays.is_empty());
        assert!(service.sink.plays.is_empty());
    }

    #[tokio::test]
    async fn an_existing_cache_file_wins_over_stream_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("downloads/podverse")).unwrap();
        std::fs::write(
            dir.path().join("downloads/podverse/YvIRJrjZVe.mp3"),
            b"audio",
        )
        .unwrap();
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir.path(),
            50,
            mode_settings(PlaybackMode::Stream),
            Arc::new(MockStreams),
        );
        service.play_playlist(vec![stream_track()]).await.unwrap();

        assert_eq!(service.sink.sources, vec![PlaybackSourceKind::File]);
        assert_eq!(
            service.snapshot().source_kind,
            Some(PlaybackSourceKind::File)
        );
    }

    #[tokio::test]
    async fn stream_then_download_falls_back_to_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir.path(),
            50,
            mode_settings(PlaybackMode::StreamThenDownload),
            Arc::new(FailingStreams),
        );
        service.set_wait_for_downloads(true);
        service.play_playlist(vec![stream_track()]).await.unwrap();
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);

        std::fs::create_dir_all(dir.path().join("downloads/podverse")).unwrap();
        std::fs::write(
            dir.path().join("downloads/podverse/YvIRJrjZVe.mp3"),
            b"audio",
        )
        .unwrap();
        service
            .set_download_status(
                &TrackKey::podverse("YvIRJrjZVe"),
                MusicDownloadStatus::Downloaded,
            )
            .await;

        assert_eq!(service.snapshot().status, PlaybackStatus::Playing);
        assert_eq!(service.sink.sources, vec![PlaybackSourceKind::File]);
    }

    #[tokio::test]
    async fn stream_mode_does_not_fall_back_to_download() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir.path(),
            50,
            mode_settings(PlaybackMode::Stream),
            Arc::new(FailingStreams),
        );
        service.set_wait_for_downloads(true);
        assert!(service.play_playlist(vec![stream_track()]).await.is_err());
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
    }

    #[tokio::test]
    async fn stream_mode_with_no_source_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = PlaybackService::with_streams(
            MockSink::default(),
            dir.path(),
            50,
            mode_settings(PlaybackMode::Stream),
            Arc::new(MockStreams),
        );
        service.set_wait_for_downloads(true);
        let mut track = stream_track();
        track.source = None;
        assert!(service.play_playlist(vec![track]).await.is_err());
        assert_eq!(service.snapshot().status, PlaybackStatus::Stopped);
        assert!(service.sink.plays.is_empty());
    }

    fn drain_sync(
        rx: &mut tokio::sync::mpsc::Receiver<PositionSyncEvent>,
    ) -> Vec<PositionSyncEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn drain_scrobble(
        rx: &mut tokio::sync::broadcast::Receiver<ScrobbleEvent>,
    ) -> Vec<ScrobbleEvent> {
        let mut events = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        events
    }

    fn rss_track() -> Track {
        Track {
            provider: common_structs::ProviderId::Rss,
            track_id: "episode-1".to_string(),
            title: "Episode 1".to_string(),
            author: "Show".to_string(),
            album: "Show".to_string(),
            duration: "30:00".to_string(),
            source: Some(Box::new(common_structs::TrackSource {
                url: "https://example.com/ep1.mp3".to_string(),
                mime: Some("audio/mpeg".to_string()),
                length: None,
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: Some(Box::new(common_structs::TrackMetadata {
                feed_url: Some("https://example.com/feed.xml".to_string()),
                ..Default::default()
            })),
            liked: None,
        }
    }

    #[tokio::test]
    async fn start_seek_and_pause_emit_sync_events() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        service.set_position_sync(tx);
        service.play_playlist(tracks(1)).await.unwrap();
        service.seek(Duration::from_secs(30)).unwrap();
        service.pause().unwrap();
        let events = drain_sync(&mut rx);
        assert!(
            events.iter().any(|event| matches!(
                event,
                PositionSyncEvent::Read { key, .. } if key.id == "video-0"
            )),
            "start must emit a Read, got {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                PositionSyncEvent::Write { position, .. }
                    if *position == Duration::from_secs(30)
            )),
            "seek and pause must emit a Write at 30s, got {events:?}"
        );
    }

    #[tokio::test]
    async fn a_music_play_emits_now_playing() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        service.set_scrobble_sender(tx);
        service.play_playlist(tracks(1)).await.unwrap();

        let events = drain_scrobble(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [ScrobbleEvent::NowPlaying { track, .. }] if track.track_id == "video-0"
            ),
            "start must emit now-playing, got {events:?}"
        );
    }

    #[tokio::test]
    async fn half_the_track_scrobbles_once() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        service.set_scrobble_sender(tx);
        service.play_playlist(tracks(1)).await.unwrap();
        drain_scrobble(&mut rx);

        service.position = Duration::from_secs(89);
        service.started_at = None;
        service.tick().await.unwrap();
        assert!(drain_scrobble(&mut rx).is_empty(), "89s is below half");

        service.position = Duration::from_secs(91);
        service.tick().await.unwrap();
        service.tick().await.unwrap();
        let events = drain_scrobble(&mut rx);
        assert_eq!(events.len(), 1, "one play emits one scrobble");
        assert!(matches!(
            &events[0],
            ScrobbleEvent::Scrobble { track, .. } if track.track_id == "video-0"
        ));
    }

    #[tokio::test]
    async fn a_long_track_scrobbles_after_four_minutes() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        service.set_scrobble_sender(tx);
        service.play_playlist(long_tracks(1)).await.unwrap();
        drain_scrobble(&mut rx);

        service.position = Duration::from_secs(241);
        service.started_at = None;
        service.tick().await.unwrap();

        let events = drain_scrobble(&mut rx);
        assert!(
            matches!(events.as_slice(), [ScrobbleEvent::Scrobble { .. }]),
            "a long track must scrobble at four minutes, got {events:?}"
        );
    }

    #[tokio::test]
    async fn an_rss_episode_does_not_scrobble() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        service.set_scrobble_sender(tx);
        service.play_playlist(vec![rss_track()]).await.unwrap();
        drain_scrobble(&mut rx);

        service.position = Duration::from_secs(3600);
        service.started_at = None;
        service.tick().await.unwrap();

        assert!(drain_scrobble(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn seek_emits_sync_write_with_rss_identity() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        service.set_position_sync(tx);
        service.play_playlist(vec![rss_track()]).await.unwrap();
        service.seek(Duration::from_secs(60)).unwrap();
        let events = drain_sync(&mut rx);
        assert!(
            events.iter().any(|event| matches!(
                event,
                PositionSyncEvent::Write {
                    feed_url,
                    enclosure_url,
                    ..
                } if feed_url.as_deref() == Some("https://example.com/feed.xml")
                    && enclosure_url.as_deref() == Some("https://example.com/ep1.mp3")
            )),
            "RSS seek must carry the feed and enclosure URLs, got {events:?}"
        );
    }

    #[tokio::test]
    async fn track_finish_emits_sync_finished() {
        let mut service = service();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        service.set_position_sync(tx);
        service.play_playlist(tracks(1)).await.unwrap();
        service.on_track_finished().await.unwrap();
        let events = drain_sync(&mut rx);
        assert!(
            events.iter().any(|event| matches!(
                event,
                PositionSyncEvent::Finished { duration, .. }
                    if *duration == Some(Duration::from_secs(180))
            )),
            "finish must emit a Finished event, got {events:?}"
        );
    }

    #[tokio::test]
    async fn apply_remote_position_adopts_newer_remote() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.seek(Duration::from_secs(5)).unwrap();
        let key = TrackKey::youtube("video-0");
        let adopted =
            service.apply_remote_position(&key, Duration::from_secs(60), Some(now_secs() + 1000));
        assert!(adopted);
        assert!(service.sink.seeks.contains(&Duration::from_secs(60)));
        assert_eq!(service.saved_position(&key), Some(Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn apply_remote_position_sets_resume_when_stopped() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.stop();
        let key = TrackKey::youtube("video-0");
        let adopted =
            service.apply_remote_position(&key, Duration::from_secs(60), Some(now_secs() + 1000));
        assert!(adopted);
        service.play().await.unwrap();
        assert!(service.sink.seeks.contains(&Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn apply_remote_position_ignores_older_remote() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.seek(Duration::from_secs(30)).unwrap();
        let key = TrackKey::youtube("video-0");
        let adopted = service.apply_remote_position(
            &key,
            Duration::from_secs(60),
            Some(now_secs().saturating_sub(1000)),
        );
        assert!(!adopted);
        assert!(!service.sink.seeks.contains(&Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn apply_remote_position_handles_extreme_timestamps_and_positions() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        let key = TrackKey::youtube("video-0");
        service
            .positions
            .set(&key, Duration::from_secs(30), u64::MAX);

        assert!(!service.apply_remote_position(&key, Duration::from_secs(60), Some(u64::MAX)));

        service.positions.remove(&key);
        assert!(!service.apply_remote_position(&key, Duration::MAX, Some(now_secs() + 1000)));
        assert_eq!(service.saved_position(&key), None);
    }

    #[tokio::test]
    async fn apply_remote_position_ignores_remote_after_local_clear() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.seek(Duration::from_secs(30)).unwrap();
        service.seek(Duration::ZERO).unwrap();
        let key = TrackKey::youtube("video-0");
        assert_eq!(service.saved_position(&key), None);
        let adopted =
            service.apply_remote_position(&key, Duration::from_secs(60), Some(now_secs()));
        assert!(!adopted);
    }

    #[tokio::test]
    async fn apply_remote_position_ignores_remote_at_end() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        let key = TrackKey::youtube("video-0");
        let adopted =
            service.apply_remote_position(&key, Duration::from_secs(179), Some(now_secs() + 1000));
        assert!(!adopted);
        assert_eq!(service.saved_position(&key), None);
    }

    #[tokio::test]
    async fn apply_remote_position_without_a_timestamp_fills_an_empty_map() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        let key = TrackKey::youtube("video-0");
        let adopted = service.apply_remote_position(&key, Duration::from_secs(60), None);
        assert!(adopted);
        assert_eq!(service.saved_position(&key), Some(Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn apply_remote_position_without_a_timestamp_keeps_a_local_entry() {
        let mut service = service();
        service.play_playlist(tracks(1)).await.unwrap();
        service.seek(Duration::from_secs(5)).unwrap();
        let key = TrackKey::youtube("video-0");
        let adopted = service.apply_remote_position(&key, Duration::from_secs(60), None);
        assert!(!adopted);
        assert_eq!(service.saved_position(&key), Some(Duration::from_secs(5)));
    }
}
