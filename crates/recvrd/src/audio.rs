use common_structs::SampleFormat;
use player::{PlayError, Player, PlayerOptions};
use recvrd_core::{AudioOutput, AudioSink, PlaybackSource, Track};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

enum AudioCommand {
    Play {
        source: PlaybackSource,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Pause,
    Resume {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Stop,
    Seek {
        position: Duration,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Volume {
        volume: u8,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Mute {
        muted: bool,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
}

/// Delay before the audio thread retries a dead output stream.
const STREAM_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Longest delay between output stream retries.
const STREAM_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
/// Longest wait for a local file to open and start decoding.
const AUDIO_START_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for a remote stream to connect and decode its headers.
/// A slow CDN can take several seconds to send the first bytes.
const STREAM_START_TIMEOUT: Duration = Duration::from_secs(30);

/// The wait limit for one play request.
fn start_timeout(is_stream: bool) -> Duration {
    if is_stream {
        STREAM_START_TIMEOUT
    } else {
        AUDIO_START_TIMEOUT
    }
}

/// Wait for the audio thread while its stream task can still run.
///
/// A remote stream downloads on the Tokio runtime. Blocking a worker
/// without `block_in_place` lets the runtime starve that task.
fn wait_for_audio_reply<T>(
    response: &mpsc::Receiver<T>,
    timeout: Duration,
) -> Result<T, mpsc::RecvTimeoutError> {
    let multi_thread = tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi_thread {
        tokio::task::block_in_place(|| response.recv_timeout(timeout))
    } else {
        response.recv_timeout(timeout)
    }
}

/// A rodio sink that lives on a dedicated thread, so the non-Send audio stream
/// never enters the async runtime.
pub struct RodioSink {
    tx: mpsc::Sender<AudioCommand>,
    finished: Arc<AtomicBool>,
    stream_failed: Arc<AtomicBool>,
    position: Arc<Mutex<Option<Duration>>>,
    duration: Arc<Mutex<Option<Duration>>>,
    audio: AudioOutput,
}

/// Drain queued player errors from the channel.
///
/// The player reports async seek errors through this channel. The audio
/// thread calls this function on each loop turn, so a queued error reaches
/// the log instead of sitting unread.
fn drain_player_errors(receiver: &flume::Receiver<PlayError>) -> Vec<PlayError> {
    receiver.try_iter().collect()
}

/// Split drained player errors into a stream failure flag and the rest.
///
/// A stream runtime error means the output stream is dead. The caller
/// drops the player and rebuilds it, so it needs the flag, not the error.
fn split_stream_errors(errors: Vec<PlayError>) -> (bool, Vec<PlayError>) {
    let mut stream_failed = false;
    let mut rest = Vec::new();
    for error in errors {
        if matches!(error, PlayError::StreamRuntimeError(_)) {
            stream_failed = true;
        } else {
            rest.push(error);
        }
    }
    (stream_failed, rest)
}

impl RodioSink {
    pub fn spawn(initial_volume: u8, sample_rate: u32, format: SampleFormat) -> Self {
        let (tx, rx) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(true));
        let thread_finished = finished.clone();
        let stream_failed = Arc::new(AtomicBool::new(false));
        let thread_stream_failed = stream_failed.clone();
        let position = Arc::new(Mutex::new(None));
        let thread_position = position.clone();
        let duration = Arc::new(Mutex::new(None));
        let thread_duration = duration.clone();
        let audio = AudioOutput {
            sample_rate,
            format,
        };

        thread::Builder::new()
            .name("recvrd-audio".to_string())
            .spawn(move || {
                let (error_tx, error_rx) = flume::unbounded();
                let mut volume = initial_volume.min(100);
                let mut muted = false;
                let mut player = match Player::new(error_tx.clone(), PlayerOptions::new(volume).with_audio(sample_rate, format)) {
                    Ok(player) => Some(player),
                    Err(error) => {
                        log::error!("audio output unavailable: {error:?}; retrying on play");
                        None
                    }
                };
                let mut playing = false;
                let mut retry_at: Option<Instant> = None;
                let mut retry_delay = STREAM_RETRY_DELAY;

                loop {
                    let (stream_failed, errors) =
                        split_stream_errors(drain_player_errors(&error_rx));
                    for error in errors {
                        log::warn!("async player error: {error:?}");
                    }
                    if stream_failed {
                        log::warn!("audio stream failed; dropping the output stream");
                        *thread_position.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            player.as_ref().map(|player| player.elapsed());
                        player = None;
                        *thread_duration.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                        thread_stream_failed.store(true, Ordering::SeqCst);
                        thread_finished.store(false, Ordering::SeqCst);
                        playing = false;
                        retry_at = Some(Instant::now() + retry_delay);
                    }
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(AudioCommand::Play { source, reply }) => {
                            if player.is_none() {
                                match Player::new(error_tx.clone(), PlayerOptions::new(volume).with_audio(sample_rate, format)) {
                                    Ok(mut new_player) => {
                                        log::info!("audio output available");
                                        new_player.set_output_muted(muted);
                                        player = Some(new_player);
                                        retry_at = None;
                                        retry_delay = STREAM_RETRY_DELAY;
                                    }
                                    Err(error) => {
                                        log::error!("audio output unavailable: {error:?}");
                                        thread_finished.store(true, Ordering::SeqCst);
                                        playing = false;
                                        let _ = reply.send(Err(format!("{error:?}")));
                                        continue;
                                    }
                                }
                            }

                            let Some(player) = player.as_mut() else {
                                let _ = reply.send(Err("audio output unavailable".to_string()));
                                continue;
                            };
                            let result = match source {
                                PlaybackSource::File(path) => player.play(&path),
                                PlaybackSource::Stream(reader) => player.play_reader(
                                    reader.reader,
                                    reader.length,
                                    reader.mime.as_deref(),
                                    reader.seekable,
                                ),
                            };
                            match result {
                                Ok(()) => {
                                    *thread_duration.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                        player.duration().map(Duration::from_secs_f64);
                                    *thread_position.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(player.elapsed());
                                    thread_finished.store(false, Ordering::SeqCst);
                                    playing = true;
                                    let _ = reply.send(Ok(()));
                                }
                                Err(error) => {
                                    log::error!("failed to start playback: {error:?}");
                                    *thread_duration.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                                    thread_finished.store(true, Ordering::SeqCst);
                                    playing = false;
                                    let _ = reply.send(Err(format!("{error:?}")));
                                }
                            }
                        }
                        Ok(AudioCommand::Pause) => {
                            if let Some(player) = player.as_mut() {
                                player.pause();
                            }
                        }
                        Ok(AudioCommand::Resume { reply }) => {
                            if let Some(player) = player.as_mut() {
                                player.resume();
                            }
                            let _ = reply.send(Ok(()));
                        }
                        Ok(AudioCommand::Stop) => {
                            if let Some(player) = player.as_mut() {
                                player.stop();
                            }
                            *thread_position.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                            *thread_duration.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                            thread_finished.store(true, Ordering::SeqCst);
                            playing = false;
                        }
                        Ok(AudioCommand::Seek { position, reply }) => {
                            let Some(player) = player.as_mut() else {
                                let _ = reply.send(Err("audio output unavailable".to_string()));
                                continue;
                            };
                            match player.try_seek_to(position) {
                                Ok(()) => {
                                    *thread_position.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(position);
                                    let _ = reply.send(Ok(()));
                                }
                                Err(error) => {
                                    log::warn!("seek failed: {error:?}");
                                    let _ = reply.send(Err(format!("{error:?}")));
                                }
                            }
                        }
                        Ok(AudioCommand::Volume {
                            volume: new_volume,
                            reply,
                        }) => {
                            volume = new_volume;
                            if let Some(player) = player.as_mut() {
                                player.set_volume(volume as i32);
                            }
                            let _ = reply.send(Ok(()));
                        }
                        Ok(AudioCommand::Mute { muted: new_muted, reply }) => {
                            muted = new_muted;
                            if let Some(player) = player.as_mut() {
                                player.set_output_muted(muted);
                            }
                            let _ = reply.send(Ok(()));
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if playing && player.as_ref().is_some_and(Player::is_finished) {
                                thread_finished.store(true, Ordering::SeqCst);
                                playing = false;
                            }
                            if player.is_none()
                                && let Some(when) = retry_at
                                && Instant::now() >= when
                            {
                                match Player::new(error_tx.clone(), PlayerOptions::new(volume).with_audio(sample_rate, format)) {
                                    Ok(mut new_player) => {
                                        log::info!("audio output available");
                                        new_player.set_output_muted(muted);
                                        player = Some(new_player);
                                        retry_at = None;
                                        retry_delay = STREAM_RETRY_DELAY;
                                    }
                                    Err(error) => {
                                        log::warn!(
                                            "audio output unavailable: {error:?}; retrying in {} seconds",
                                            retry_delay.as_secs()
                                        );
                                        retry_at = Some(Instant::now() + retry_delay);
                                        retry_delay =
                                            (retry_delay * 2).min(STREAM_RETRY_MAX_DELAY);
                                    }
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .ok();

        Self {
            tx,
            finished,
            stream_failed,
            position,
            duration,
            audio,
        }
    }

    fn send(&self, command: AudioCommand) -> Result<(), std::io::Error> {
        self.tx
            .send(command)
            .map_err(|_| std::io::Error::other("audio thread is not running"))
    }
}

impl AudioSink for RodioSink {
    type Error = std::io::Error;

    fn play(&mut self, _track: &Track, source: PlaybackSource) -> Result<(), Self::Error> {
        let timeout = start_timeout(matches!(source, PlaybackSource::Stream(_)));
        let (reply, response) = mpsc::sync_channel(1);
        self.send(AudioCommand::Play { source, reply })?;
        match wait_for_audio_reply(&response, timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(std::io::Error::other(message)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The audio thread can still finish loading a stream after
                // this wait ends. Stop it so it does not play on its own.
                let _ = self.send(AudioCommand::Stop);
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "audio start timed out",
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::other("audio thread stopped"))
            }
        }
    }

    fn pause(&mut self) -> Result<(), Self::Error> {
        self.send(AudioCommand::Pause)
    }

    fn resume(&mut self) -> Result<(), Self::Error> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send(AudioCommand::Resume { reply })?;
        match wait_for_audio_reply(&response, Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(std::io::Error::other(message)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "audio resume timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::other("audio thread stopped"))
            }
        }
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        self.send(AudioCommand::Stop)
    }

    fn seek(&mut self, position: Duration) -> Result<(), Self::Error> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send(AudioCommand::Seek { position, reply })?;
        match wait_for_audio_reply(&response, Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(std::io::Error::other(message)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "audio seek timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::other("audio thread stopped"))
            }
        }
    }

    fn set_volume(&mut self, volume: u8) -> Result<(), Self::Error> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send(AudioCommand::Volume { volume, reply })?;
        match wait_for_audio_reply(&response, Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(std::io::Error::other(message)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "audio volume update timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::other("audio thread stopped"))
            }
        }
    }

    fn set_output_muted(&mut self, muted: bool) -> Result<(), Self::Error> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send(AudioCommand::Mute { muted, reply })?;
        match wait_for_audio_reply(&response, Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(std::io::Error::other(message)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "audio mute update timed out",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::other("audio thread stopped"))
            }
        }
    }

    fn duration(&self) -> Option<Duration> {
        *self
            .duration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn take_stream_error(&mut self) -> bool {
        self.stream_failed.swap(false, Ordering::SeqCst)
    }

    fn position(&self) -> Option<Duration> {
        *self
            .position
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn output_format(&self) -> Option<AudioOutput> {
        Some(self.audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_streams_wait_longer_than_files() {
        assert_eq!(start_timeout(false), AUDIO_START_TIMEOUT);
        assert_eq!(start_timeout(true), STREAM_START_TIMEOUT);
        assert!(STREAM_START_TIMEOUT > AUDIO_START_TIMEOUT);
    }

    #[test]
    fn waiting_for_audio_does_not_starve_the_runtime() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            let (reply, response) = mpsc::sync_channel::<Result<(), String>>(1);
            tokio::spawn(async move {
                reply.send(Ok(())).unwrap();
            });
            tokio::spawn(async move { wait_for_audio_reply(&response, Duration::from_secs(1)) })
                .await
                .unwrap()
        });
        assert!(result.is_ok());
    }

    #[test]
    fn drain_player_errors_returns_queued_errors() {
        let (sender, receiver) = flume::unbounded();
        sender
            .send(PlayError::Io(std::io::Error::other("seek failed")))
            .unwrap();
        sender
            .send(PlayError::Io(std::io::Error::other("second error")))
            .unwrap();

        let drained = drain_player_errors(&receiver);
        assert_eq!(drained.len(), 2);

        assert!(drain_player_errors(&receiver).is_empty());
    }

    #[test]
    fn drain_player_errors_returns_empty_for_an_empty_channel() {
        let (_sender, receiver) = flume::unbounded::<PlayError>();

        assert!(drain_player_errors(&receiver).is_empty());
    }

    #[test]
    fn split_stream_errors_flags_a_stream_failure() {
        let errors = vec![PlayError::StreamRuntimeError(
            "alsa::poll() returned POLLERR".to_string(),
        )];

        let (stream_failed, rest) = split_stream_errors(errors);

        assert!(stream_failed);
        assert!(rest.is_empty());
    }

    #[test]
    fn split_stream_errors_keeps_other_errors() {
        let errors = vec![
            PlayError::Io(std::io::Error::other("seek failed")),
            PlayError::StreamRuntimeError("alsa::poll() returned POLLERR".to_string()),
        ];

        let (stream_failed, rest) = split_stream_errors(errors);

        assert!(stream_failed);
        assert_eq!(rest.len(), 1);
        assert!(matches!(rest[0], PlayError::Io(_)));
    }

    #[test]
    fn split_stream_errors_reports_no_failure_without_a_stream_error() {
        let errors = vec![PlayError::Io(std::io::Error::other("seek failed"))];

        let (stream_failed, rest) = split_stream_errors(errors);

        assert!(!stream_failed);
        assert_eq!(rest.len(), 1);
    }
}
