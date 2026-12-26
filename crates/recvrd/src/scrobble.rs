//! Helpers shared by the scrobble workers.

use recvrd_core::{ScrobbleEvent, Track};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

/// A duration longer than this is not sent to a scrobble service.
pub(crate) const MAX_DURATION_SECS: u64 = 24 * 60 * 60;
/// Delay before a failed call or an offline queue tries again.
pub(crate) const RETRY_DELAY: Duration = Duration::from_secs(30);
/// Maximum queued scrobbles. The oldest leaves when the queue is full.
const MAX_QUEUED: usize = 1000;

/// Parse a `m:ss` or `h:mm:ss` duration, in seconds.
pub(crate) fn duration_secs(text: &str) -> Option<u64> {
    let parts: Vec<&str> = text.split(':').collect();
    let (seconds, minutes, hours) = match parts.as_slice() {
        [seconds] => (seconds.parse::<u64>().ok()?, 0, 0),
        [minutes, seconds] => (
            seconds.parse::<u64>().ok()?,
            minutes.parse::<u64>().ok()?,
            0,
        ),
        [hours, minutes, seconds] => (
            seconds.parse::<u64>().ok()?,
            minutes.parse::<u64>().ok()?,
            hours.parse::<u64>().ok()?,
        ),
        _ => return None,
    };
    let total = hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?;
    (total > 0 && total <= MAX_DURATION_SECS).then_some(total)
}

/// A failure from a scrobble call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScrobbleError {
    /// The call may succeed later.
    Retry(String),
    /// The call will not succeed with the same input.
    Permanent(String),
}

impl std::fmt::Display for ScrobbleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retry(message) | Self::Permanent(message) => f.write_str(message),
        }
    }
}

/// The network calls that a scrobble worker makes. Each service
/// implements its own request format and error classification.
// The async-trait macro adds a duplicate must_use attribute.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub(crate) trait ScrobbleClient: Send + Sync + 'static {
    /// The service name for log messages.
    fn name(&self) -> &'static str;
    async fn now_playing(&self, track: &Track) -> Result<(), ScrobbleError>;
    async fn scrobble(&self, track: &Track, started_at: u64) -> Result<(), ScrobbleError>;
}

/// A queued scrobble with its original start time.
type QueuedScrobble = (Track, u64);

/// Drain play events for one scrobble service. A failed call or an
/// offline play stays in memory and goes out after a retry delay.
pub(crate) struct ScrobbleWorker<C: ScrobbleClient> {
    client: C,
    offline: Arc<AtomicBool>,
    events: broadcast::Receiver<ScrobbleEvent>,
    queue: VecDeque<QueuedScrobble>,
    retry_delay: Duration,
    retry_at: Option<Instant>,
}

impl<C: ScrobbleClient> ScrobbleWorker<C> {
    /// Start the worker with a client and a retry delay. Tests use a
    /// local server and a short delay.
    pub(crate) fn start(
        client: C,
        offline: Arc<AtomicBool>,
        retry_delay: Duration,
        events: broadcast::Receiver<ScrobbleEvent>,
    ) {
        tokio::spawn(
            Self {
                client,
                offline,
                events,
                queue: VecDeque::new(),
                retry_delay,
                retry_at: None,
            }
            .run(),
        );
    }

    async fn run(mut self) {
        loop {
            self.flush().await;
            let mut wait = self
                .retry_at
                .map(|at| at.saturating_duration_since(Instant::now()))
                .unwrap_or(self.retry_delay);
            // Check a waiting queue and offline mode more often, so a
            // reconnect flush starts within one second.
            if self.offline.load(Ordering::SeqCst) || !self.queue.is_empty() {
                wait = wait.min(Duration::from_secs(1));
            }
            match tokio::time::timeout(wait, self.events.recv()).await {
                Ok(Ok(event)) => self.handle(event).await,
                Ok(Err(broadcast::error::RecvError::Lagged(count))) => {
                    log::warn!("the {} worker lagged by {count} events", self.client.name());
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => return,
                Err(_) => {}
            }
        }
    }

    async fn handle(&mut self, event: ScrobbleEvent) {
        match event {
            ScrobbleEvent::NowPlaying { track, .. } => {
                if self.offline.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(error) = self.client.now_playing(&track).await {
                    log::warn!("{} now-playing failed: {error}", self.client.name());
                }
            }
            ScrobbleEvent::Scrobble { track, started_at } => {
                if self.offline.load(Ordering::SeqCst) {
                    self.enqueue(track, started_at);
                    return;
                }
                match self.client.scrobble(&track, started_at).await {
                    Ok(()) => {}
                    Err(ScrobbleError::Permanent(message)) => {
                        log::warn!("{} rejected a scrobble: {message}", self.client.name());
                    }
                    Err(ScrobbleError::Retry(message)) => {
                        log::warn!("{} scrobble failed: {message}", self.client.name());
                        self.enqueue(track, started_at);
                        self.retry_at = Some(Instant::now() + self.retry_delay);
                    }
                }
            }
        }
    }

    /// Send every queued scrobble in order. A failed call stops the
    /// pass and sets the next retry time.
    async fn flush(&mut self) {
        if self.offline.load(Ordering::SeqCst) {
            return;
        }
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        while let Some((track, started_at)) = self.queue.pop_front() {
            match self.client.scrobble(&track, started_at).await {
                Ok(()) => {}
                Err(ScrobbleError::Permanent(message)) => {
                    log::warn!(
                        "{} rejected a queued scrobble: {message}",
                        self.client.name()
                    );
                }
                Err(ScrobbleError::Retry(message)) => {
                    log::warn!("{} queued scrobble failed: {message}", self.client.name());
                    self.queue.push_front((track, started_at));
                    self.retry_at = Some(Instant::now() + self.retry_delay);
                    return;
                }
            }
        }
        self.retry_at = None;
    }

    fn enqueue(&mut self, track: Track, started_at: u64) {
        if self.queue.len() >= MAX_QUEUED {
            self.queue.pop_front();
            log::warn!(
                "the {} scrobble queue is full; dropped the oldest play",
                self.client.name()
            );
        }
        self.queue.push_back((track, started_at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockClient {
        outcomes: Mutex<Vec<Result<(), ScrobbleError>>>,
        scrobbles: Mutex<Vec<(String, u64)>>,
    }

    impl MockClient {
        fn new(outcomes: Vec<Result<(), ScrobbleError>>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes),
                scrobbles: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl ScrobbleClient for MockClient {
        fn name(&self) -> &'static str {
            "Test"
        }

        async fn now_playing(&self, _track: &Track) -> Result<(), ScrobbleError> {
            Ok(())
        }

        async fn scrobble(&self, track: &Track, started_at: u64) -> Result<(), ScrobbleError> {
            self.scrobbles
                .lock()
                .unwrap()
                .push((track.track_id.clone(), started_at));
            self.outcomes.lock().unwrap().pop().unwrap_or(Ok(()))
        }
    }

    fn track(track_id: &str) -> Track {
        Track {
            provider: common_structs::ProviderId::Youtube,
            track_id: track_id.to_string(),
            title: "Title".to_string(),
            author: "Artist".to_string(),
            ..Default::default()
        }
    }

    fn worker(outcomes: Vec<Result<(), ScrobbleError>>) -> ScrobbleWorker<MockClient> {
        let (_sender, events) = broadcast::channel(4);
        ScrobbleWorker {
            client: MockClient::new(outcomes),
            offline: Arc::new(AtomicBool::new(false)),
            events,
            queue: VecDeque::new(),
            retry_delay: Duration::from_millis(10),
            retry_at: None,
        }
    }

    #[test]
    fn duration_parsing_rejects_values_outside_the_supported_range() {
        assert_eq!(duration_secs("3:05"), Some(185));
        assert_eq!(duration_secs("1:02:03"), Some(3723));
        assert_eq!(duration_secs("0:00"), None);
        assert_eq!(duration_secs("bad"), None);
        assert_eq!(duration_secs("18446744073709551615:00"), None);
        assert_eq!(duration_secs("18446744073709551615:59:59"), None);
        assert_eq!(duration_secs("25:00:00"), None);
    }

    #[tokio::test]
    async fn a_permanent_error_does_not_queue_the_scrobble() {
        let mut worker = worker(vec![Err(ScrobbleError::Permanent("bad".to_string()))]);
        worker
            .handle(ScrobbleEvent::Scrobble {
                track: track("video1"),
                started_at: 1_700_000_000,
            })
            .await;
        assert!(worker.queue.is_empty());
        assert!(worker.retry_at.is_none());
    }

    #[tokio::test]
    async fn a_retry_error_queues_the_scrobble() {
        let mut worker = worker(vec![Err(ScrobbleError::Retry("later".to_string()))]);
        worker
            .handle(ScrobbleEvent::Scrobble {
                track: track("video1"),
                started_at: 1_700_000_000,
            })
            .await;
        assert_eq!(worker.queue.len(), 1);
        assert_eq!(worker.queue[0].0.track_id, "video1");
        assert!(worker.retry_at.is_some());
    }

    #[tokio::test]
    async fn the_queue_drops_the_oldest_entry_when_full() {
        let mut worker = worker(vec![]);
        for index in 0..=MAX_QUEUED {
            worker.enqueue(track(&index.to_string()), 1);
        }
        assert_eq!(worker.queue.len(), MAX_QUEUED);
        assert_eq!(worker.queue.front().unwrap().0.track_id, "1");
        assert_eq!(
            worker.queue.back().unwrap().0.track_id,
            MAX_QUEUED.to_string()
        );
    }
}
