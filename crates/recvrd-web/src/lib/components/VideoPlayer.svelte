<script lang="ts">
  import type { PlaybackSnapshot } from '@api/PlaybackSnapshot';
  import type { AppStore } from '../store.svelte';

  let { store }: { store: AppStore } = $props();

  let error = $state<string | null>(null);
  let video = $state<HTMLVideoElement | null>(null);

  /// How close the muted video must be to the daemon clock before audio
  /// hands over to it. A smaller gap than this is inaudible.
  const PLAYING_TOLERANCE_SECS = 0.02;
  const PAUSED_TOLERANCE_SECS = 0.02;
  const STABLE_MS = 60;
  /// Larger drift is fixed with a seek instead of playing faster or slower.
  const COARSE_SEEK_SECS = 1.5;
  /// Muted catch-up speed: correct the drift over this window, up to 50%.
  const RATE_CATCHUP_SECS = 0.2;
  const MAX_RATE_ADJUST = 0.5;
  /// First quality guess for how long a remote Range seek takes. Later
  /// seeks learn the real duration from the seeked event.
  const INITIAL_SEEK_SECS = 0.15;
  /// MP3 audio decoders and MP4/AAC video decoders prime differently, so
  /// align the picture slightly ahead of the daemon clock. The measured
  /// ~43 ms codec offset minus the ~21 ms PipeWire output delay leaves a
  /// net lead of about 21 ms.
  const VIDEO_SYNC_LEAD_SECS = 0.021;
  /// Correct picture drift silently once it becomes visible. The daemon
  /// audio is never touched.
  const PLAYING_DRIFT_SECS = 0.1;
  let basePosition = 0;
  let baseAt = 0;
  let baseState: PlaybackSnapshot['state'] = 'stopped';
  let lastPosition = Number.NaN;
  let lastState: PlaybackSnapshot['state'] = 'stopped';
  let stableSince: number | null = null;
  let seekPending = false;
  let seekStartedAt = 0;
  let seekEstimateSecs = INITIAL_SEEK_SECS;
  let suppressVideoSeekSync = false;

  function notePlayback(
    playback: PlaybackSnapshot,
    updatedAt = store.playbackUpdatedAt || Date.now(),
  ): void {
    if (playback.position_secs !== lastPosition || playback.state !== lastState) {
      lastPosition = playback.position_secs;
      lastState = playback.state;
      basePosition = playback.position_secs;
      baseAt = updatedAt;
      baseState = playback.state;
    }
  }

  function targetPosition(playback: PlaybackSnapshot): number {
    if (playback.state === 'playing' && baseState === 'playing') {
      return basePosition + (Date.now() - baseAt) / 1000;
    }
    return basePosition;
  }

  function syncTarget(playback: PlaybackSnapshot): number {
    return (
      targetPosition(playback) +
      (store.videoUsesDaemonAudio ? VIDEO_SYNC_LEAD_SECS : 0)
    );
  }

  /// The video dialog renders the picture while the daemon keeps the
  /// audio stream. Keeping the element silent avoids a second audio source
  /// and lets video alignment seek without touching playback.
  function silenceVideo(element: HTMLVideoElement): void {
    try {
      element.volume = 0;
      element.muted = true;
    } catch {
      // Ignore media property errors.
    }
  }

  function syncVideoAudio(element: HTMLVideoElement): void {
    if (store.videoUsesDaemonAudio) {
      silenceVideo(element);
      return;
    }
    try {
      element.volume = Math.max(0, Math.min(1, store.volume / 100));
      element.muted = false;
    } catch {
      // Ignore media property errors.
    }
  }

  function handleVolumeChange(): void {
    const element = video;
    if (element && store.videoUsesDaemonAudio) silenceVideo(element);
  }

  function setRate(element: HTMLVideoElement, rate: number): void {
    try {
      if (element.playbackRate !== rate) element.playbackRate = rate;
    } catch {
      // Ignore media property errors.
    }
  }

  function attemptPlay(element: HTMLVideoElement): void {
    try {
      const result = element.play();
      if (result && typeof result.catch === 'function') {
        void result.catch(() => {});
      }
    } catch {
      // Browser autoplay policies can reject play().
    }
  }

  function attemptPause(element: HTMLVideoElement): void {
    try {
      element.pause();
    } catch {
      // jsdom does not implement pause().
    }
  }

  function seekToPosition(element: HTMLVideoElement, target: number): void {
    if (!Number.isFinite(target) || target < 0) return;
    let position = target;
    if (Number.isFinite(element.duration) && element.duration > 0) {
      position = Math.min(position, Math.max(0, element.duration - 0.1));
    }
    const current = Number.isFinite(element.currentTime) ? element.currentTime : 0;
    if (!element.seeking && Math.abs(current - position) < 0.001) return;
    stableSince = null;
    seekPending = true;
    seekStartedAt = Date.now();
    setRate(element, 1);
    try {
      element.currentTime = position;
    } catch {
      // jsdom does not implement seeking.
      seekPending = false;
      seekStartedAt = 0;
    }
  }

  function finishSeek(): void {
    if (!seekPending) return;
    const duration = (Date.now() - seekStartedAt) / 1000;
    if (Number.isFinite(duration) && duration >= 0 && duration < 1.5) {
      const measured = Math.min(duration, 1.0);
      seekEstimateSecs = Math.min(
        1.0,
        seekEstimateSecs * 0.25 + measured * 0.75,
      );
    }
    seekPending = false;
    seekStartedAt = 0;
  }

  function markHandoffReady(element: HTMLVideoElement): void {
    const now = Date.now();
    if (stableSince === null) stableSince = now;
    if (now - stableSince < STABLE_MS) return;
    stableSince = null;
    setRate(element, 1);
    void store.finishVideoHandoff(element.currentTime);
  }

  function syncPreparing(
    element: HTMLVideoElement,
    playback: PlaybackSnapshot,
  ): void {
    notePlayback(playback);
    silenceVideo(element);
    if (element.readyState < 1) {
      setRate(element, 1);
      return;
    }
    const playing = playback.state === 'playing';
    if (playing) {
      if (element.paused && !element.ended) attemptPlay(element);
    } else if (!element.paused) {
      attemptPause(element);
    }
    if (element.seeking || seekPending) {
      stableSince = null;
      return;
    }
    const target = syncTarget(playback);
    if (!Number.isFinite(target) || target < 0) return;
    const current = Number.isFinite(element.currentTime) ? element.currentTime : 0;
    if (!playing) {
      setRate(element, 1);
      if (Math.abs(target - current) > PAUSED_TOLERANCE_SECS) {
        seekToPosition(element, target);
        return;
      }
      if (element.paused) {
        markHandoffReady(element);
      } else {
        stableSince = null;
      }
      return;
    }
    if (element.readyState < 3 || element.paused || element.ended) {
      stableSince = null;
      return;
    }
    const error = target - current;
    if (Math.abs(error) > COARSE_SEEK_SECS) {
      seekToPosition(element, target + seekEstimateSecs);
      return;
    }
    if (Math.abs(error) <= PLAYING_TOLERANCE_SECS) {
      setRate(element, 1);
      markHandoffReady(element);
      return;
    }
    stableSince = null;
    const adjust = Math.max(
      -MAX_RATE_ADJUST,
      Math.min(MAX_RATE_ADJUST, error / RATE_CATCHUP_SECS),
    );
    setRate(element, 1 + adjust);
  }

  function syncPlayingVideo(
    element: HTMLVideoElement,
    playback: PlaybackSnapshot,
  ): void {
    notePlayback(playback);
    if (!store.videoUsesDaemonAudio || store.currentIsVideo) return;
    if (element.seeking || seekPending) return;
    if (playback.state !== 'playing') return;
    if (element.paused || element.ended || element.readyState < 3) return;
    const target = syncTarget(playback);
    if (!Number.isFinite(target) || target < 0) return;
    const current = Number.isFinite(element.currentTime) ? element.currentTime : 0;
    if (Math.abs(target - current) > PLAYING_DRIFT_SECS) {
      suppressVideoSeekSync = true;
      // The remote seek takes a moment while the video clock is frozen.
      // Aim slightly ahead so the picture catches up when the seek lands.
      seekToPosition(element, target + seekEstimateSecs);
    } else {
      setRate(element, 1);
    }
  }

  function handleLoadedMetadata(): void {
    const element = video;
    if (!element) return;
    error = null;
    stableSince = null;
    syncVideoAudio(element);
    if (store.videoPreparing) {
      const playback = store.status?.playback;
      if (!playback) return;
      notePlayback(playback);
      setRate(element, 1);
      const target = syncTarget(playback);
      if (playback.state === 'playing') {
        seekToPosition(element, target + seekEstimateSecs);
        attemptPlay(element);
      } else {
        seekToPosition(element, target);
        attemptPause(element);
      }
      return;
    }
    if (store.videoPositionSecs > 0) {
      seekToPosition(element, store.videoPositionSecs);
    }
    if (store.videoPlaying) attemptPlay(element);
  }

  function reportState(): void {
    const element = video;
    if (!element) return;
    store.updateVideoState(
      element.currentTime,
      !element.paused && !element.ended,
    );
  }

  function handlePlay(): void {
    reportState();
    const element = video;
    if (element && !element.ended) void store.syncVideoTransport(true);
  }

  function handlePause(): void {
    reportState();
    const element = video;
    if (element && !element.ended) void store.syncVideoTransport(false);
  }

  function handleSeeking(): void {
    stableSince = null;
  }

  function handleSeeked(): void {
    finishSeek();
    reportState();
    const element = video;
    if (!element) return;
    if (suppressVideoSeekSync) {
      suppressVideoSeekSync = false;
      return;
    }
    if (!store.videoPreparing && !element.seeking) {
      const position = store.videoUsesDaemonAudio
        ? Math.max(0, element.currentTime - VIDEO_SYNC_LEAD_SECS)
        : element.currentTime;
      void store.syncVideoSeek(position);
    }
  }

  function handleEnded(): void {
    const element = video;
    if (!element) return;
    if (store.videoPreparing) {
      const playback = store.status?.playback;
      if (playback) {
        const target = syncTarget(playback);
        setRate(element, 1);
        seekToPosition(
          element,
          playback.state === 'playing' ? target + seekEstimateSecs : target,
        );
        if (playback.state === 'playing') attemptPlay(element);
      }
      return;
    }
    const position = element.duration || store.videoPositionSecs;
    store.updateVideoState(position, false);
    store.videoEnded();
  }

  $effect(() => {
    store.attachVideoElement(video);
    return () => store.attachVideoElement(null);
  });

  $effect(() => {
    void store.videoUrl;
    error = null;
    stableSince = null;
    seekPending = false;
    seekStartedAt = 0;
    seekEstimateSecs = INITIAL_SEEK_SECS;
    suppressVideoSeekSync = false;
  });

  $effect(() => {
    const element = video;
    if (!element) return;
    syncVideoAudio(element);
    if (store.videoPreparing) return;
    setRate(element, 1);
    if (
      store.videoPlaying &&
      element.readyState >= 1 &&
      element.paused &&
      !element.ended
    ) {
      attemptPlay(element);
    }
  });

  $effect(() => {
    const playback = store.status?.playback;
    const element = video;
    const url = store.videoUrl;
    if (!playback || !element || !url) return;
    notePlayback(playback);
    if (store.videoPreparing && !store.videoSwitching) {
      syncPreparing(element, playback);
    } else if (
      !store.videoSwitching &&
      store.videoUsesDaemonAudio &&
      !store.currentIsVideo
    ) {
      syncPlayingVideo(element, playback);
    }
  });

  $effect(() => {
    const timer = setInterval(() => {
      const element = video;
      const playback = store.status?.playback;
      if (!element || !playback || !store.videoOpen || store.videoSwitching) {
        return;
      }
      if (store.videoPreparing) {
        syncPreparing(element, playback);
      } else if (store.videoUsesDaemonAudio && !store.currentIsVideo) {
        syncPlayingVideo(element, playback);
      }
    }, 100);
    return () => clearInterval(timer);
  });
</script>

{#if store.videoOpen && store.videoTrack && store.videoFormat && store.videoUrl}
  <div
    class="video-backdrop"
    role="presentation"
    onclick={(event) => {
      if (event.target === event.currentTarget) void store.closeVideo();
    }}
  >
    <div class="video-dialog" role="dialog" aria-modal="true" aria-label="Video player">
      <header>
        <div class="video-title">
          <strong>{store.videoTrack.title}</strong>
          <span class="muted">{store.videoFormat.label}</span>
        </div>
        <button
          class="close"
          aria-label="Close video player"
          title="Close video player"
          onclick={() => void store.closeVideo()}
        >
          ×
        </button>
      </header>
      {#if error}
        <p class="video-error" role="alert">{error}</p>
      {/if}
      <div class="video-stage">
        <!-- svelte-ignore a11y_media_has_caption -->
        <video
          bind:this={video}
          controls={!store.videoPreparing}
          autoplay={store.videoPlaying && !store.videoPreparing}
          playsinline
          preload="auto"
          src={store.videoUrl}
          onloadedmetadata={handleLoadedMetadata}
          ontimeupdate={reportState}
          onplay={handlePlay}
          onpause={handlePause}
          onseeking={handleSeeking}
          onseeked={handleSeeked}
          onvolumechange={handleVolumeChange}
          onended={handleEnded}
          onplaying={() => (error = null)}
          onerror={() =>
            (error = 'The video could not play. Check the source or offline cache.')}
        ></video>
        {#if store.videoPreparing}
          <p class="video-loading" role="status">Buffering video…</p>
        {/if}
      </div>
    </div>
  </div>
{/if}

<style>
  .video-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 1.5rem;
    background: rgb(3 8 18 / 88%);
    backdrop-filter: blur(4px);
  }

  .video-dialog {
    width: min(72rem, 100%);
    display: flex;
    flex-direction: column;
    gap: 0.6rem;
    padding: 0.75rem;
    border: 1px solid var(--accent-2);
    border-radius: 8px;
    background: var(--bg-raised);
    box-shadow: 0 24px 80px rgb(3 8 18 / 70%);
  }

  header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 1rem;
  }

  .video-title {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
    min-width: 0;
  }

  .video-title strong {
    color: var(--accent);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .close {
    padding: 0.1rem 0.55rem;
  }

  .video-stage {
    position: relative;
    width: 100%;
    aspect-ratio: 16 / 9;
    max-height: 75vh;
    display: flex;
    align-items: center;
    justify-content: center;
    overflow: hidden;
    border-radius: 4px;
    background: #000;
  }

  .video-stage video {
    width: 100%;
    height: 100%;
    max-height: 75vh;
    object-fit: contain;
    background: #000;
  }

  .video-loading {
    position: absolute;
    top: 0.5rem;
    left: 0.5rem;
    margin: 0;
    padding: 0.15rem 0.45rem;
    border-radius: 4px;
    background: rgb(0 0 0 / 65%);
    color: var(--muted);
    font-size: 0.8rem;
    pointer-events: none;
  }

  .video-error {
    margin: 0;
    color: var(--danger);
    font-size: 0.8rem;
  }
</style>
