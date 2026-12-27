import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { tick } from 'svelte';
import type { Status } from '@api/Status';
import type { TidalLoginStatus } from '@api/TidalLoginStatus';
import { ApiError } from './api';
import {
  AppStore,
  LEGACY_PLAYER_LAYOUT_KEY,
  LEGACY_PROVIDER_KEY,
  PLAYER_LAYOUT_KEY,
  PROVIDER_KEY,
  VISUALIZER_KEY,
  readPlayerLayout,
  readProvider,
  removeQueueItem,
  reorderQueue,
} from './store.svelte';
import {
  FakeEventSource,
  downloadStatus,
  makeApi,
  makeHistoryEntry,
  makePlaylist,
  makePlaylistDetail,
  makeProviderInfo,
  makeQueue,
  makeStatus,
  makeFormattedTrack,
  makeTrack,
  makeTrackDetail,
} from '../test/fixtures';

function setup() {
  const api = makeApi();
  const sources: FakeEventSource[] = [];
  const store = new AppStore(api, {
    createEventSource: (url) => {
      const source = new FakeEventSource(url);
      sources.push(source);
      return source;
    },
    toastTtlMs: 1000,
    searchDebounceMs: 250,
  });
  return { api, store, sources };
}

function deferred<T>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((promiseResolve, promiseReject) => {
    resolve = promiseResolve;
    reject = promiseReject;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 8; index += 1) {
    await Promise.resolve();
  }
}

describe('queue helpers', () => {
  const queue = () => makeQueue([makeTrack('v0'), makeTrack('v1'), makeTrack('v2')]);

  it('moves items and keeps the current index', () => {
    const input = queue();
    const moved = reorderQueue(input, 2, 0);
    expect(moved.items.map((item) => item.track.track_id)).toEqual(['v2', 'v0', 'v1']);
    expect(moved.current).toBe(1);

    const same = reorderQueue(input, 1, 1);
    expect(same).toBe(input);
  });

  it('removes items and clamps the current index', () => {
    const removed = removeQueueItem(queue(), 0);
    expect(removed.items.map((item) => item.track.track_id)).toEqual(['v1', 'v2']);
    expect(removed.current).toBe(0);

    const last = removeQueueItem(makeQueue([makeTrack('v0')]), 0);
    expect(last.current).toBeNull();
  });
});

describe('AppStore', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    window.history.replaceState(null, '', '/');
    localStorage.clear();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('initializes state and connects the event stream', async () => {
    const { api, store, sources } = setup();
    await store.init();

    expect(api.status).toHaveBeenCalledOnce();
    expect(api.playlists).toHaveBeenCalledOnce();
    expect(api.providers).toHaveBeenCalledOnce();
    expect(store.providers).toHaveLength(1);
    expect(store.activeProvider).toBe('youtube');
    expect(store.activeProviderName).toBe('YouTube Music');
    expect(store.playlists).toHaveLength(2);
    expect(sources[0].url).toBe('/api/events');

    sources[0].open();
    expect(store.connection).toBe('online');
    store.dispose();
  });

  it('starts a stopped track through resume so the saved position is kept', async () => {
    const { api, store } = setup();
    const current = makeTrack('v1');
    const stopped = makeStatus({
      playback: { ...makeStatus().playback, state: 'stopped', current },
    });
    vi.mocked(api.status).mockResolvedValue(stopped);
    await store.init();

    await store.togglePlayback();

    expect(api.resume).toHaveBeenCalledOnce();
    expect(api.playTrack).not.toHaveBeenCalled();
    store.dispose();
  });

  it('refreshes status and queue after the event stream reconnects', async () => {
    const { api, store, sources } = setup();
    await store.init();
    expect(api.status).toHaveBeenCalledOnce();

    sources[0].open();
    expect(store.connection).toBe('online');

    sources[0].fail();
    // Backoff is the default 1000 ms; the stream has no jitter override
    // here, so advancing past the maximum delay reconnects it.
    vi.advanceTimersByTime(1000);
    expect(sources).toHaveLength(2);
    sources[1].open();

    expect(api.status).toHaveBeenCalledTimes(2);
    expect(api.queue).toHaveBeenCalledTimes(1);
    store.dispose();
  });

  it('sends a fresh status on reconnect before new events apply', async () => {
    const { api, store, sources } = setup();
    await store.init();
    expect(api.status).toHaveBeenCalledOnce();

    sources[0].open();
    sources[0].fail();
    // Backoff is the default 1000 ms; advancing past the maximum
    // delay reconnects it.
    await vi.advanceTimersByTimeAsync(1000);
    expect(sources).toHaveLength(2);
    sources[1].open();

    // The reconnect refresh runs before any event on the new stream.
    expect(api.status).toHaveBeenCalledTimes(2);
    sources[1].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 20,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    expect(store.status?.playback.position_secs).toBe(20);
    store.dispose();
  });

  it('refreshes status after 2 s without playback events and retries the stream after 5 s', async () => {
    const { api, store, sources } = setup();
    api.status = vi.fn(async () =>
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 12,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await store.init();
    expect(api.status).toHaveBeenCalledOnce();
    expect(store.status?.playback.position_secs).toBe(12);

    sources[0].open();
    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });

    // The daemon reports a later position when the status is re-read.
    api.status = vi.fn(async () =>
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 14,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );

    await vi.advanceTimersByTimeAsync(1999);
    expect(api.status).not.toHaveBeenCalled();
    expect(sources).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(1);
    expect(api.status).toHaveBeenCalledOnce();
    await vi.waitFor(() => {
      expect(store.status?.playback.position_secs).toBe(14);
    });

    await vi.advanceTimersByTimeAsync(3000);
    expect(sources).toHaveLength(2);
    expect(sources[0].closed).toBe(true);
    expect(sources[1].closed).toBe(false);
    store.dispose();
  });

  it('backs off stream retries when rebuilt streams stay silent', async () => {
    const { api, store, sources } = setup();
    api.status = vi.fn(async () =>
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 12,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await store.init();

    sources[0].open();
    const playing = {
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    };
    sources[0].emit(playing);

    // The rebuilt streams send heartbeats but no playback events.
    // The heartbeats keep the EventStream 20 s silence watchdog quiet,
    // so the source counts measure the store retry, not an SSE reconnect.
    // Advance in 5 s steps and heartbeat the newest source each step.
    const heartbeatNewest = () => {
      const current = sources[sources.length - 1];
      if (!current.closed) current.emitNamed('heartbeat', {});
    };
    const advanceSilent = async (ms: number) => {
      for (let t = 0; t < ms; t += 5000) {
        await vi.advanceTimersByTimeAsync(5000);
        heartbeatNewest();
      }
    };

    // First retry still fires at 5 s.
    await advanceSilent(5000);
    expect(sources).toHaveLength(2);
    sources[1].open();

    // Second retry waits 10 s, not 5 s.
    await advanceSilent(5000);
    expect(sources).toHaveLength(2);
    await advanceSilent(5000);
    expect(sources).toHaveLength(3);
    sources[2].open();

    // Third retry waits 20 s.
    await advanceSilent(10000);
    expect(sources).toHaveLength(3);
    await advanceSilent(10000);
    expect(sources).toHaveLength(4);
    sources[3].open();

    // Fourth retry waits 40 s.
    await advanceSilent(20000);
    expect(sources).toHaveLength(4);
    await advanceSilent(20000);
    expect(sources).toHaveLength(5);
    sources[4].open();

    // The threshold caps at 60 s.
    await advanceSilent(30000);
    expect(sources).toHaveLength(5);
    await advanceSilent(30000);
    expect(sources).toHaveLength(6);
    store.dispose();
  });

  it('resets the retry backoff when a rebuilt stream publishes again', async () => {
    const { api, store, sources } = setup();
    api.status = vi.fn(async () =>
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 12,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await store.init();

    sources[0].open();
    const playing = {
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    };
    sources[0].emit(playing);

    await vi.advanceTimersByTimeAsync(5000);
    expect(sources).toHaveLength(2);
    sources[1].open();

    // The rebuilt stream recovers: a playback event resets the
    // backoff, so the next silence retries at 5 s again, not 10 s.
    sources[1].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 13,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });

    await vi.advanceTimersByTimeAsync(4999);
    expect(sources).toHaveLength(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(sources).toHaveLength(3);
    store.dispose();
  });

  it('ignores a stale status refresh after a newer playback event', async () => {
    const { api, store, sources } = setup();
    await store.init();
    sources[0].open();
    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    expect(store.status?.playback.position_secs).toBe(12);

    // Hold the refresh response while a newer event arrives.
    let resolveStatus!: (status: ReturnType<typeof makeStatus>) => void;
    api.status = vi.fn(
      () =>
        new Promise<ReturnType<typeof makeStatus>>((resolve) => {
          resolveStatus = resolve;
        }),
    );
    const refresh = store.refreshStatus();
    expect(api.status).toHaveBeenCalledTimes(1);

    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 30,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    expect(store.status?.playback.position_secs).toBe(30);

    resolveStatus(
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 14,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await refresh;
    expect(store.status?.playback.position_secs).toBe(30);
    store.dispose();
  });

  it('ignores a stale status refresh after a seek', async () => {
    const { api, store, sources } = setup();
    await store.init();
    sources[0].open();
    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    expect(store.status?.playback.position_secs).toBe(12);

    // Hold the refresh response while the user seeks.
    let resolveStatus!: (status: ReturnType<typeof makeStatus>) => void;
    api.status = vi.fn(
      () =>
        new Promise<ReturnType<typeof makeStatus>>((resolve) => {
          resolveStatus = resolve;
        }),
    );
    const refresh = store.refreshStatus();
    expect(api.status).toHaveBeenCalledTimes(1);

    await store.seek(45);
    expect(store.status?.playback.position_secs).toBe(45);

    resolveStatus(
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 14,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await refresh;
    expect(store.status?.playback.position_secs).toBe(45);
    store.dispose();
  });

  it('ignores a stale reconnect refresh after a newer playback event', async () => {
    const { api, store, sources } = setup();
    await store.init();
    sources[0].open();
    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });

    // Hold the reconnect refresh while a newer event arrives.
    let resolveStatus!: (status: ReturnType<typeof makeStatus>) => void;
    api.status = vi.fn(
      () =>
        new Promise<ReturnType<typeof makeStatus>>((resolve) => {
          resolveStatus = resolve;
        }),
    );
    sources[0].fail();
    // Backoff is the default 1000 ms; advancing past the maximum
    // delay reconnects it.
    await vi.advanceTimersByTimeAsync(1000);
    expect(sources).toHaveLength(2);
    sources[1].open();
    expect(api.status).toHaveBeenCalledTimes(1);

    sources[1].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 30,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    expect(store.status?.playback.position_secs).toBe(30);

    resolveStatus(
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 14,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    // Flush the refresh promise so a stale apply would land first.
    await Promise.resolve();
    await Promise.resolve();
    expect(store.status?.playback.position_secs).toBe(30);
    store.dispose();
  });

  it('does not start the fallback timer when paused', async () => {
    const { api, store, sources } = setup();
    api.status = vi.fn(async () =>
      makeStatus({
        playback: {
          state: 'paused',
          current: makeTrack('v1'),
          position_secs: 10,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await store.init();

    sources[0].open();
    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'paused',
        current: makeTrack('v1'),
        position_secs: 10,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });

    await vi.advanceTimersByTimeAsync(10000);
    expect(api.status).toHaveBeenCalledOnce();
    expect(sources).toHaveLength(1);
    store.dispose();
  });

  it('does not start the fallback timer when stopped', async () => {
    const { api, store, sources } = setup();
    await store.init();
    expect(store.status?.playback.state).toBe('stopped');

    await vi.advanceTimersByTimeAsync(10000);
    expect(api.status).toHaveBeenCalledOnce();
    expect(sources).toHaveLength(1);
    store.dispose();
  });

  it('clears the fallback timer on pause', async () => {
    const { api, store, sources } = setup();
    api.status = vi.fn(async () =>
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: 12,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      }),
    );
    await store.init();

    sources[0].open();
    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    await vi.advanceTimersByTimeAsync(1000);
    expect(api.status).toHaveBeenCalledOnce();

    sources[0].emit({
      type: 'playback',
      playback: {
        state: 'paused',
        current: makeTrack('v1'),
        position_secs: 12,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    await vi.advanceTimersByTimeAsync(10000);
    expect(api.status).toHaveBeenCalledOnce();
    expect(sources).toHaveLength(1);
    store.dispose();
  });

  it('clears the expired banner after the event stream reconnects', async () => {
    const { api, store, sources } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo({
        auth: {
          state: 'expired',
          source: '/tmp/headers.txt',
          message: 'The YouTube Music session expired.',
        },
      }),
    ]);
    await store.init();
    expect(store.activeProviderInfo?.auth.state).toBe('expired');

    // The daemon restarted with a fresh cookie: providers now report ok.
    api.providers = vi.fn(async () => [makeProviderInfo()]);
    sources[0].open();
    expect(store.connection).toBe('online');
    sources[0].fail();
    vi.advanceTimersByTime(1000);
    expect(sources).toHaveLength(2);
    sources[1].open();

    await vi.waitFor(() => {
      expect(store.activeProviderInfo?.auth.state).toBe('ok');
    });
    // The fresh mock serves only the reconnect fetch; init used the
    // expired mock that this test replaced.
    expect(api.providers).toHaveBeenCalledTimes(1);
    store.dispose();
  });

  it('loads providers and scopes the library to the default', async () => {
    const { api, store } = setup();
    await store.init();
    expect(api.providers).toHaveBeenCalledOnce();
    expect(store.providers).toHaveLength(1);
    expect(store.activeProvider).toBe('youtube');
    expect(api.playlists).toHaveBeenCalledWith('youtube');
    expect(store.canCreatePlaylist).toBe(true);
    // Switching to the active provider again does nothing.
    await store.setProvider('youtube');
    expect(api.playlists).toHaveBeenCalledTimes(1);
    store.dispose();
  });

  it('hides playlist creation when the provider lacks the capability', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo({
        capabilities: {
          search: true,
          library: true,
          playlists: true,
          playlist_create: false,
          playlist_edit: false,
          track_like: false,
          downloads: true,
          covers: true,
        },
      }),
    ]);
    await store.init();
    expect(store.canCreatePlaylist).toBe(false);
    expect(store.canEditPlaylist).toBe(false);
    store.dispose();
  });

  it('loads RSS feeds when the RSS provider is active', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({
        id: 'rss',
        name: 'RSS',
        default: false,
        capabilities: {
          search: true,
          library: true,
          playlists: true,
          playlist_create: false,
          playlist_edit: false,
          track_like: false,
          downloads: true,
          covers: true,
        },
        auth: { state: 'ok', source: null, message: null },
      }),
    ]);
    await store.init();
    await store.setProvider('rss');
    expect(store.isRssProvider).toBe(true);
    expect(store.canCreatePlaylist).toBe(false);
    expect(api.rssFeeds).toHaveBeenCalled();
    expect(store.rssFeeds).toHaveLength(1);
    expect(store.rssFeeds[0].title).toBe('Test Tones');
    store.dispose();
  });

  it('shows the TIDAL login error after a failed login start', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({
        id: 'tidal',
        name: 'TIDAL',
        default: false,
        auth: {
          state: 'missing',
          source: null,
          message: 'TIDAL login is required.',
        },
        playback: 'stream',
        playback_modes: ['stream'],
      }),
    ]);
    let status: TidalLoginStatus = {
      state: 'logged_out',
      message: 'TIDAL login is required.',
    };
    api.tidalLoginStatus = vi.fn(async () => status);
    api.startTidalLogin = vi.fn(async () => {
      throw new ApiError('TIDAL refused the login: bad client', 'upstream_error', 502);
    });
    await store.init();
    await store.setProvider('tidal');
    expect(store.tidalLogin?.state).toBe('logged_out');
    status = {
      state: 'error',
      message: 'TIDAL refused the login: bad client',
    };
    await store.startTidalLogin();
    expect(store.tidalLogin).toEqual({
      state: 'error',
      message: 'TIDAL refused the login: bad client',
    });
    expect(api.tidalLoginStatus).toHaveBeenCalledTimes(2);
    store.dispose();
  });

  it('adds, refreshes and removes RSS feeds', async () => {
    const { api, store } = setup();
    await store.init();
    await store.loadRssFeeds();
    expect(store.rssFeeds).toHaveLength(1);

    expect(await store.addRssFeed('https://example.com/other.xml')).toBe(true);
    expect(store.rssFeeds).toHaveLength(2);
    expect(api.addRssFeed).toHaveBeenCalledWith('https://example.com/other.xml');

    const refreshed = await store.refreshRssFeed('0123456789abcdef');
    expect(refreshed).toBe(true);
    expect(api.refreshRssFeed).toHaveBeenCalledWith('0123456789abcdef');

    expect(await store.refreshRssFeeds()).toBe(true);
    expect(api.refreshRssFeeds).toHaveBeenCalled();

    expect(await store.removeRssFeed('0123456789abcdef')).toBe(true);
    expect(store.rssFeeds).toHaveLength(1);
    expect(api.removeRssFeed).toHaveBeenCalledWith('0123456789abcdef');
    store.dispose();
  });

  it('toggles and persists the player layout', () => {
    const { store } = setup();
    expect(store.playerLayout).toBe('compact');

    store.togglePlayerLayout();
    expect(store.playerLayout).toBe('terminal');
    expect(localStorage.getItem(PLAYER_LAYOUT_KEY)).toBe('terminal');

    const { store: reloaded } = setup();
    expect(reloaded.playerLayout).toBe('terminal');
    reloaded.togglePlayerLayout();
    expect(reloaded.playerLayout).toBe('compact');
    expect(localStorage.getItem(PLAYER_LAYOUT_KEY)).toBe('compact');
    store.dispose();
    reloaded.dispose();
  });

  it('reads the previous player layout and provider keys', () => {
    localStorage.setItem(LEGACY_PLAYER_LAYOUT_KEY, 'terminal');
    localStorage.setItem(LEGACY_PROVIDER_KEY, 'rss');

    expect(readPlayerLayout()).toBe('terminal');
    expect(readProvider(['youtube', 'rss'])).toBe('rss');
  });

  it('prefers the new player layout and provider keys', () => {
    localStorage.setItem(LEGACY_PLAYER_LAYOUT_KEY, 'terminal');
    localStorage.setItem(LEGACY_PROVIDER_KEY, 'rss');
    localStorage.setItem(PLAYER_LAYOUT_KEY, 'compact');
    localStorage.setItem(PROVIDER_KEY, 'youtube');

    expect(readPlayerLayout()).toBe('compact');
    expect(readProvider(['youtube', 'rss'])).toBe('youtube');
  });

  it('opens and closes the full player', () => {
    const { store } = setup();
    expect(store.fullPlayerOpen).toBe(false);

    store.openFullPlayer();
    expect(store.fullPlayerOpen).toBe(true);

    store.closeOverlays();
    expect(store.fullPlayerOpen).toBe(false);

    store.toggleFullPlayer();
    expect(store.fullPlayerOpen).toBe(true);
    store.closeFullPlayer();
    expect(store.fullPlayerOpen).toBe(false);
    store.dispose();
  });

  it('applies snapshot, playback, queue and download events', async () => {
    const { store, sources } = setup();
    await store.init();
    const source = sources[0];

    const tracks = [makeTrack('v1'), makeTrack('v2')];
    source.emit({
      type: 'snapshot',
      status: makeStatus({
        playback: {
          state: 'playing',
          current: tracks[0],
          position_secs: 3,
          volume: 70,
          repeat: 'all',
          shuffle: true,
        },
      }),
      queue: makeQueue(tracks),
    });
    expect(store.status?.playback.volume).toBe(70);
    expect(store.volume).toBe(70);
    expect(store.queue?.items).toHaveLength(2);

    source.emit({
      type: 'playback',
      playback: {
        state: 'playing',
        current: tracks[0],
        position_secs: 12,
        volume: 70,
        repeat: 'all',
        shuffle: true,
      },
    });
    expect(store.status?.playback.position_secs).toBe(12);

    source.emit({
      type: 'download',
      provider: 'youtube',
      track_id: 'v1',
      status: downloadStatus('failed'),
    });
    expect(store.queue?.items[0].download.state).toBe('failed');
    expect(store.downloadStatusFor(tracks[0]).state).toBe('failed');

    source.emit({ type: 'queue', queue: makeQueue(tracks, { current: 1 }) });
    expect(store.queue?.current).toBe(1);
    store.dispose();
  });

  it('adds error events as dismissible toasts', async () => {
    const { store } = setup();
    await store.init();
    store.handleEvent({
      type: 'error',
      error: { code: 'internal_error', message: 'audio device lost' },
    });
    expect(store.toasts).toHaveLength(1);
    expect(store.toasts[0].severity).toBe('error');
    expect(store.toasts[0].message).toBe('audio device lost');

    store.dismissToast(store.toasts[0].id);
    expect(store.toasts).toHaveLength(0);
    store.dispose();
  });

  it('auto-dismisses toasts', async () => {
    const { store } = setup();
    await store.init();
    store.notify('info', 'hello');
    expect(store.toasts).toHaveLength(1);
    vi.advanceTimersByTime(1001);
    expect(store.toasts).toHaveLength(0);
    store.dispose();
  });

  it('shows reconnecting and offline states, then recovers', async () => {
    const { store, sources } = setup();
    await store.init();
    sources[0].open();
    expect(store.connection).toBe('online');

    sources[0].fail();
    expect(store.connection).toBe('reconnecting');
    vi.advanceTimersByTime(5000);
    expect(store.connection).toBe('offline');

    sources.at(-1)!.open();
    expect(store.connection).toBe('online');
    store.dispose();
  });

  it('rolls back an optimistic volume change on error', async () => {
    const { api, store } = setup();
    await store.init();
    api.setVolume = vi.fn(async () => {
      throw new ApiError('volume failed', 'internal_error', 500);
    });

    await store.setVolume(75);
    expect(store.volume).toBe(50);
    expect(store.status?.playback.volume).toBe(50);
    expect(store.toasts.at(-1)?.message).toContain('volume failed');
    store.dispose();
  });

  it('rolls back a failed seek', async () => {
    const { api, store } = setup();
    await store.init();
    const track = makeTrack('v1');
    store.status = makeStatus({
      playback: {
        state: 'playing',
        current: track,
        position_secs: 10,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    api.seek = vi.fn(async () => {
      throw new ApiError('seek failed', 'internal_error', 500);
    });

    await store.seek(60);

    expect(store.status?.playback.position_secs).toBe(10);
    expect(store.toasts.at(-1)?.message).toContain('seek failed');
    store.dispose();
  });

  it('rolls back an optimistic queue reorder on error', async () => {
    const { api, store } = setup();
    await store.init();
    const tracks = [makeTrack('v0'), makeTrack('v1')];
    store.queue = makeQueue(tracks, { current: 0 });
    api.queueReorder = vi.fn(async () => {
      throw new ApiError('bad index', 'bad_request', 400);
    });

    await store.reorderQueue(0, 1);
    expect(store.queue?.items.map((item) => item.track.track_id)).toEqual([
      'v0',
      'v1',
    ]);
    expect(store.toasts.at(-1)?.message).toContain('bad index');
    store.dispose();
  });

  it('creates, renames and deletes playlists', async () => {
    const { api, store } = setup();
    await store.init();

    expect(await store.createPlaylist('Mix')).toBe(true);
    expect(api.createPlaylist).toHaveBeenCalledWith({
      title: 'Mix',
      description: '',
      privacy: 'private',
    });
    expect(store.toasts.at(-1)?.message).toContain('Created');

    await store.openPlaylist('p1');
    expect(await store.renamePlaylist('p1', 'New name')).toBe(true);
    expect(api.updatePlaylist).toHaveBeenCalledWith('p1', { title: 'New name' });
    expect(store.playlist?.playlist.name).toBe('New name');
    expect(store.view).toMatchObject({ kind: 'playlist', id: 'p1', name: 'New name' });

    expect(await store.deletePlaylist('p1')).toBe(true);
    expect(api.deletePlaylist).toHaveBeenCalledWith('p1');
    expect(store.view).toEqual({ kind: 'library' });
    store.dispose();
  });

  it('adds, moves and removes playlist tracks', async () => {
    const { api, store } = setup();
    await store.init();
    await store.openPlaylist('p1');

    expect(await store.addPlaylistTracks('p1', 'youtube', ['v3'])).toBe(true);
    expect(api.addPlaylistTracks).toHaveBeenCalledWith('p1', 'youtube', ['v3']);
    expect(store.playlist?.tracks.map((track) => track.track_id)).toContain('v3');

    expect(await store.movePlaylistTrack('p1', 0, 1)).toBe(true);
    expect(api.movePlaylistTrack).toHaveBeenCalledWith('p1', 0, 1);
    expect(store.selection).toBe(1);

    expect(await store.removePlaylistTrack('p1', 0)).toBe(true);
    expect(api.removePlaylistTracks).toHaveBeenCalledWith('p1', [0]);
    expect(store.playlist?.tracks).toHaveLength(2);
    store.dispose();
  });

  it('adds search results to a playlist in add mode', async () => {
    const { api, store } = setup();
    await store.init();
    await store.openPlaylist('p1');
    store.openSearchForPlaylist('p1');

    expect(store.searchMode).toBe('add-to-playlist');
    expect(store.searchPlaylistId).toBe('p1');
    expect(store.searchTargetName).toBe('Playlist p1');

    await store.addSearchSelection(makeTrack('v9'));
    expect(api.addPlaylistTracks).toHaveBeenCalledWith('p1', 'youtube', ['v9']);
    expect(store.searchOpen).toBe(true);
    expect(api.playTrack).not.toHaveBeenCalled();

    store.openSearch();
    expect(store.searchMode).toBe('normal');
    await store.addSearchSelection(makeTrack('v8'));
    expect(api.playTrack).toHaveBeenCalledWith(makeTrack('v8'));
    expect(store.searchOpen).toBe(false);
    store.dispose();
  });

  it('debounces search input', async () => {
    const { api, store } = setup();
    await store.init();
    store.setSearchQuery('civilization');
    expect(api.search).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(250);
    expect(api.search).toHaveBeenCalledWith('civilization', 'youtube');
    expect(store.searchResults?.tracks).toHaveLength(2);
    store.dispose();
  });

  it('queues tracks and reports success', async () => {
    const { api, store } = setup();
    await store.init();
    const track = makeTrack('v9');
    await store.queueTrack(track);
    expect(api.queueAdd).toHaveBeenCalledWith(track, undefined);
    expect(store.toasts.at(-1)?.message).toContain('Queued');
    store.dispose();
  });

  it('queues tracks next', async () => {
    const { api, store } = setup();
    await store.init();
    const track = makeTrack('v9');
    await store.queueNextTrack(track);
    expect(api.queueAdd).toHaveBeenCalledWith(track, 'next');
    expect(store.toasts.at(-1)?.message).toContain('next');
    store.dispose();
  });

  it('loads geek stats for a track', async () => {
    const { api, store } = setup();
    const track = makeTrack('v9');
    await store.openGeekStats(track);
    expect(api.trackStats).toHaveBeenCalledWith('youtube', 'v9');
    expect(store.geekStatsOpen).toBe(true);
    expect(store.geekStats?.track.track_id).toBe('v9');
    store.closeGeekStats();
    expect(store.geekStatsOpen).toBe(false);
    store.dispose();
  });

  it('toggles and stores the visualizer choice', () => {
    const { store } = setup();
    store.visualizerOn = false;
    store.toggleVisualizer();
    expect(store.visualizerOn).toBe(true);
    expect(localStorage.getItem(VISUALIZER_KEY)).toBe('on');
    store.toggleVisualizer();
    expect(store.visualizerOn).toBe(false);
    expect(localStorage.getItem(VISUALIZER_KEY)).toBe('off');
    store.dispose();
  });
  it('opens a playlist from the location hash', async () => {
    window.history.replaceState(null, '', '/#/playlist/p1');
    const { api, store } = setup();
    await store.init();
    expect(api.playlist).toHaveBeenCalledWith('p1', 'youtube');
    expect(store.view).toEqual({ kind: 'playlist', provider: 'youtube', id: 'p1' });
    expect(store.playlist?.tracks).toHaveLength(2);
    expect(window.location.hash).toBe('#/playlist/youtube/p1');
    store.dispose();
  });

  it('opens a provider-scoped playlist URL and selects its provider', async () => {
    window.history.replaceState(null, '', '/#/playlist/podverse/LJ24');
    localStorage.setItem(PROVIDER_KEY, 'youtube');
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'podverse', name: 'Podverse', default: false }),
    ]);
    await store.init();

    expect(store.activeProvider).toBe('podverse');
    expect(api.playlists).toHaveBeenCalledWith('podverse');
    expect(api.playlist).toHaveBeenCalledWith('LJ24', 'podverse');
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'podverse',
      id: 'LJ24',
    });
    expect(window.location.hash).toBe('#/playlist/podverse/LJ24');
    store.dispose();
  });

  it('opens a legacy playlist URL with the stored provider', async () => {
    window.history.replaceState(null, '', '/#/playlist/p1');
    localStorage.setItem(PROVIDER_KEY, 'rss');
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'rss', name: 'RSS', default: false }),
    ]);
    await store.init();

    expect(api.playlist).toHaveBeenCalledWith('p1', 'rss');
    expect(store.view).toEqual({ kind: 'playlist', provider: 'rss', id: 'p1' });
    expect(window.location.hash).toBe('#/playlist/rss/p1');
    store.dispose();
  });

  const youtubePlaylistId = 'VLPLEuTNuVCEhNzkvPXmcaJr4dRrjnWM-uxW';

  it('uses YouTube for a legacy YouTube playlist URL', async () => {
    window.history.replaceState(null, '', `/#/playlist/${youtubePlaylistId}`);
    localStorage.setItem(PROVIDER_KEY, 'podverse');
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'podverse', name: 'Podverse', default: false }),
    ]);
    await store.init();

    expect(api.playlist).toHaveBeenCalledWith(youtubePlaylistId, 'youtube');
    expect(api.playlist).not.toHaveBeenCalledWith(youtubePlaylistId, 'podverse');
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'youtube',
      id: youtubePlaylistId,
    });
    expect(window.location.hash).toBe(`#/playlist/youtube/${youtubePlaylistId}`);
    store.dispose();
  });

  it('corrects a YouTube playlist URL that names Podverse', async () => {
    window.history.replaceState(
      null,
      '',
      `/#/playlist/podverse/${youtubePlaylistId}`,
    );
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'podverse', name: 'Podverse', default: false }),
    ]);
    await store.init();

    expect(api.playlist).toHaveBeenCalledWith(youtubePlaylistId, 'youtube');
    expect(api.playlist).not.toHaveBeenCalledWith(youtubePlaylistId, 'podverse');
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'youtube',
      id: youtubePlaylistId,
    });
    expect(window.location.hash).toBe(`#/playlist/youtube/${youtubePlaylistId}`);
    store.dispose();
  });

  it('opens and plays list playlists with the list provider', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'podverse', name: 'Podverse', default: false }),
    ]);
    await store.init();
    const playlist = store.playlists[0];
    expect(store.playlistsProvider).toBe('youtube');

    store.activeProvider = 'podverse';
    await store.openListedPlaylist(playlist);
    expect(api.playlist).toHaveBeenLastCalledWith(playlist.id, 'youtube');

    store.activeProvider = 'podverse';
    await store.playListedPlaylist(playlist);
    expect(api.playPlaylist).toHaveBeenLastCalledWith(playlist.id, 'youtube');
    store.dispose();
  });

  it('reports a playlist for an unconfigured provider', async () => {
    window.history.replaceState(null, '', '/#/playlist/podverse/LJ24');
    const { api, store } = setup();
    api.providers = vi.fn(async () => [makeProviderInfo()]);
    await store.init();

    expect(api.playlist).not.toHaveBeenCalled();
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'podverse',
      id: 'LJ24',
    });
    expect(store.error).toMatch(/belongs to podverse, which is not configured/i);
    expect(store.playlistLoading).toBe(false);
    store.dispose();
  });

  it('reports a playlist URL with an unknown provider', async () => {
    window.history.replaceState(null, '', '/#/playlist/nope/p1');
    const { api, store } = setup();
    await store.init();

    expect(store.view).toEqual({ kind: 'library' });
    expect(api.playlist).not.toHaveBeenCalled();
    expect(store.toasts.at(-1)?.message).toContain('unknown provider');
    store.dispose();
  });

  it('closes a playlist when the provider changes', async () => {
    window.history.replaceState(null, '', '/#/playlist/youtube/VLPL123');
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'podverse', name: 'Podverse', default: false }),
    ]);
    await store.init();
    expect(api.playlist).toHaveBeenCalledWith('VLPL123', 'youtube');

    await store.setProvider('podverse');

    expect(store.view).toEqual({ kind: 'library' });
    expect(api.playlist).toHaveBeenCalledTimes(1);
    expect(api.playlists).toHaveBeenLastCalledWith('podverse');
    expect(window.location.hash).toBe('#/library');
    store.dispose();
  });

  it('does not send a Podverse playlist to YouTube after a switch', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'podverse', name: 'Podverse', default: false }),
    ]);
    await store.init();
    await store.setProvider('podverse');
    await store.openPlaylist('LJ24', 'Podcast');
    expect(api.playlist).toHaveBeenCalledWith('LJ24', 'podverse');

    await store.setProvider('youtube');

    expect(store.view).toEqual({ kind: 'library' });
    expect(api.playlist).not.toHaveBeenCalledWith('LJ24', 'youtube');
    expect(api.playlist).toHaveBeenCalledTimes(1);
    store.dispose();
  });

  it('plays the open playlist with the provider in the view', async () => {
    const { api, store } = setup();
    await store.init();
    store.view = {
      kind: 'playlist',
      provider: 'rss',
      id: 'p1',
      name: 'Playlist p1',
    };

    await store.playSelectedPlaylist();

    expect(api.playPlaylist).toHaveBeenCalledWith('p1', 'rss');
    store.dispose();
  });

  it('reloads the open playlist with its provider after an offline change', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'rss', name: 'RSS', default: false }),
    ]);
    await store.init();
    await store.openPlaylist('p1', 'Playlist p1', 'rss');
    expect(api.playlist).toHaveBeenLastCalledWith('p1', 'rss');

    await store.setOffline(true);

    expect(api.playlist).toHaveBeenLastCalledWith('p1', 'rss');
    expect(store.view).toMatchObject({ kind: 'playlist', provider: 'rss', id: 'p1' });
    store.dispose();
  });

  it('opens the history view and loads entries', async () => {
    const { api, store } = setup();
    const entry = makeHistoryEntry();
    api.history = vi.fn(async () => [entry]);
    await store.openHistory();
    expect(store.view).toEqual({ kind: 'history' });
    expect(store.history).toEqual([entry]);
    expect(store.historyLoading).toBe(false);
    expect(window.location.hash).toBe('#/history');
    store.dispose();
  });

  it('opens history from the location hash', async () => {
    window.history.replaceState(null, '', '/#/history');
    const { api, store } = setup();
    await store.init();
    expect(api.history).toHaveBeenCalled();
    expect(store.view).toEqual({ kind: 'history' });
    expect(store.history).toEqual([]);
    store.dispose();
  });

  it('reloads the auth state after an expired-session error', async () => {
    const { api, store } = setup();
    await store.init();
    vi.mocked(api.providers).mockClear();
    vi.mocked(api.status).mockClear();
    api.search = vi.fn(async () => {
      throw new ApiError('The YouTube Music session expired.', 'auth_expired', 401);
    });
    api.providers = vi.fn(async () => [
      makeProviderInfo({
        auth: {
          state: 'expired',
          source: '/tmp/headers.txt',
          message: 'The YouTube Music session expired.',
        },
      }),
    ]);
    api.status = vi.fn(async () =>
      makeStatus({
        auth: {
          state: 'expired',
          source: '/tmp/headers.txt',
          message: 'The YouTube Music session expired.',
        },
      }),
    );
    store.searchQuery = 'test';
    await store.searchNow();

    await vi.waitFor(() => {
      expect(store.activeProviderInfo?.auth.state).toBe('expired');
    });
    expect(api.providers).toHaveBeenCalled();
    expect(api.status).toHaveBeenCalled();
    // The auth banner is the only message: no error toast.
    expect(store.toasts).toHaveLength(0);
    store.dispose();
  });

  it('shows no toast when the queue load fails with an expired session', async () => {
    const { api, store } = setup();
    await store.init();
    vi.mocked(api.providers).mockClear();
    vi.mocked(api.status).mockClear();
    api.queue = vi.fn(async () => {
      throw new ApiError('The YouTube Music session expired.', 'auth_expired', 401);
    });
    api.providers = vi.fn(async () => [
      makeProviderInfo({
        auth: {
          state: 'expired',
          source: '/tmp/headers.txt',
          message: 'The YouTube Music session expired.',
        },
      }),
    ]);
    api.status = vi.fn(async () =>
      makeStatus({
        auth: {
          state: 'expired',
          source: '/tmp/headers.txt',
          message: 'The YouTube Music session expired.',
        },
      }),
    );
    await store.refreshQueue();

    await vi.waitFor(() => {
      expect(store.activeProviderInfo?.auth.state).toBe('expired');
    });
    expect(api.providers).toHaveBeenCalled();
    expect(api.status).toHaveBeenCalled();
    // The auth banner is the only message: no error toast.
    expect(store.toasts).toHaveLength(0);
    store.dispose();
  });

  it('shows the expired state when the first library load fails', async () => {
    const api = makeApi();
    api.playlists = vi.fn(async () => {
      throw new ApiError('The YouTube Music session expired.', 'auth_expired', 401);
    });
    api.providers = vi.fn(async () => [
      makeProviderInfo({
        auth: {
          state: 'expired',
          source: '/tmp/headers.txt',
          message: 'The YouTube Music session expired.',
        },
      }),
    ]);
    const sources: FakeEventSource[] = [];
    const store = new AppStore(api, {
      createEventSource: (url) => {
        const source = new FakeEventSource(url);
        sources.push(source);
        return source;
      },
    });
    await store.init();

    expect(store.activeProviderInfo?.auth.state).toBe('expired');
    expect(store.error).toBeNull();
    store.dispose();
  });

  it('initializes with the browser EventSource by default', async () => {
    const sources: FakeEventSource[] = [];
    class BrowserSource extends FakeEventSource {
      constructor(url: string) {
        super(url);
        sources.push(this);
      }
    }
    vi.stubGlobal('EventSource', BrowserSource);
    const api = makeApi();
    const store = new AppStore(api);

    await store.init();

    expect(sources).toHaveLength(1);
    expect(store.status).not.toBeNull();
    expect(store.playlists).toHaveLength(2);
    store.dispose();
    vi.unstubAllGlobals();
  });

  it('filters playlists and exposes the selected track', async () => {
    const { store } = setup();
    await store.init();
    store.setFilter('Playlist p2');
    expect(store.filteredPlaylists).toEqual([makePlaylist('p2')]);

    store.queue = makeQueue([makeTrack('v1')]);
    store.openQueue();
    expect(store.selectedTrack?.track_id).toBe('v1');
    store.dispose();
  });

  it('toggles keyboard focus and navigates the sidebar', async () => {
    const { api, store } = setup();
    await store.init();
    expect(store.focus).toBe('main');

    store.toggleFocus();
    expect(store.focus).toBe('sidebar');
    expect(store.sidebarSelectedPlaylist?.id).toBe('p1');

    store.moveSelection(1);
    expect(store.sidebarSelection).toBe(1);
    expect(store.sidebarSelectedPlaylist?.id).toBe('p2');
    expect(store.selection).toBe(0);

    store.selectFirst();
    expect(store.sidebarSelection).toBe(0);
    store.selectLast();
    expect(store.sidebarSelection).toBe(1);

    await store.playSelected();
    expect(api.playlist).toHaveBeenCalledWith('p2', 'youtube');
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'youtube',
      id: 'p2',
      name: 'Playlist p2',
    });

    // Esc with nothing open returns focus to the main view.
    store.closeOverlays();
    expect(store.focus).toBe('main');
    store.dispose();
  });

  it('cycles providers and reports a lone provider', async () => {
    const { api, store } = setup();
    await store.init();
    await store.cycleProvider();
    expect(store.activeProvider).toBe('youtube');
    expect(store.toasts.at(-1)?.message).toContain('only provider');

    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'rss', name: 'RSS', default: false }),
    ]);
    await store.loadProviders();
    await store.cycleProvider();
    expect(store.activeProvider).toBe('rss');
    await store.cycleProvider();
    expect(store.activeProvider).toBe('youtube');
    store.dispose();
  });

  it('changes the playback mode optimistically', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({
        id: 'rss',
        name: 'RSS',
        default: false,
        playback: 'download',
        playback_modes: ['download', 'stream', 'stream_then_download'],
      }),
    ]);
    await store.loadProviders();
    await store.setProvider('rss');

    const pending = store.setPlaybackMode('stream');
    expect(store.playbackMode).toBe('stream');
    await pending;

    expect(api.setPlaybackMode).toHaveBeenCalledWith('rss', 'stream');
    expect(store.activeProviderInfo?.playback).toBe('stream');
  });

  it('restores the playback mode when the daemon rejects it', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo({
        id: 'rss',
        name: 'RSS',
        default: true,
        playback: 'download',
        playback_modes: ['download', 'stream'],
      }),
    ]);
    api.setPlaybackMode = vi.fn(async () => {
      throw new ApiError('unsupported mode', 'bad_request');
    });
    await store.loadProviders();

    await store.setPlaybackMode('stream');

    expect(store.playbackMode).toBe('download');
    expect(store.toasts.at(-1)?.severity).toBe('error');
  });

  it('turns offline mode on and reloads the cached library', async () => {
    const { api, store } = setup();
    await store.init();
    expect(store.offline).toBe(false);

    await store.setOffline(true);

    expect(api.setOffline).toHaveBeenCalledWith(true);
    expect(store.offline).toBe(true);
    expect(api.playlists).toHaveBeenCalledTimes(2);
    expect(store.toasts.at(-1)?.message).toContain('Offline mode is on');
  });

  it('loads a Podverse track description on demand', async () => {
    const { api, store } = setup();
    const track = makeTrack('YvIRJrjZVe', { provider: 'podverse' });
    store.status = makeStatus({
      playback: {
        state: 'playing',
        current: track,
        position_secs: 0,
        volume: 50,
        repeat: 'off',
        shuffle: false,
        source_kind: 'stream',
      },
    });

    store.openFullPlayer();
    await vi.waitFor(() => expect(store.trackDetail?.track.track_id).toBe('YvIRJrjZVe'));

    expect(api.trackDetail).toHaveBeenCalledWith('podverse', 'YvIRJrjZVe');
    // Opening the same track again does not fetch twice.
    store.closeFullPlayer();
    store.openFullPlayer();
    await tick();
    expect(api.trackDetail).toHaveBeenCalledOnce();
  });

  it('adjusts volume in steps and clamps', async () => {
    const { api, store } = setup();
    await store.init();
    expect(store.volume).toBe(50);

    await store.adjustVolume(5);
    expect(store.volume).toBe(55);
    expect(api.setVolume).toHaveBeenLastCalledWith(55);

    await store.adjustVolume(-5);
    expect(store.volume).toBe(50);

    await store.setVolume(98);
    await store.adjustVolume(5);
    expect(store.volume).toBe(100);
    store.dispose();
  });

  it('seeks relative to the position and clamps to the duration', async () => {
    const { api, store } = setup();
    await store.init();
    // The fake api.seek rebuilds status with no current track, so
    // re-establish playback before each relative seek.
    const playing = (position: number) =>
      makeStatus({
        playback: {
          state: 'playing',
          current: makeTrack('v1'),
          position_secs: position,
          volume: 50,
          repeat: 'off',
          shuffle: false,
        },
      });

    store.status = playing(10);
    await store.seekRelative(5);
    expect(api.seek).toHaveBeenLastCalledWith(15);

    store.status = playing(170);
    await store.seekRelative(500);
    expect(api.seek).toHaveBeenLastCalledWith(180);

    store.status = playing(10);
    await store.seekRelative(-500);
    expect(api.seek).toHaveBeenLastCalledWith(0);

    store.status = makeStatus();
    await store.seekRelative(5);
    expect(api.seek).toHaveBeenCalledTimes(3);
    store.dispose();
  });

  it('moves the selected queue item and follows it', async () => {
    // Pass the queue to makeApi so the fake queueReorder acts on the
    // same queue the store holds.
    const initial = makeQueue([makeTrack('v0'), makeTrack('v1'), makeTrack('v2')]);
    const api = makeApi({}, initial);
    const sources: FakeEventSource[] = [];
    const store = new AppStore(api, {
      createEventSource: (url) => {
        const source = new FakeEventSource(url);
        sources.push(source);
        return source;
      },
      toastTtlMs: 1000,
      searchDebounceMs: 250,
    });
    await store.init();
    store.queue = initial;
    store.openQueue();
    store.select(0);

    await store.moveSelectedQueueItem(1);
    expect(store.queue?.items.map((item) => item.track.track_id)).toEqual([
      'v1',
      'v0',
      'v2',
    ]);
    expect(store.selection).toBe(1);
    expect(api.queueReorder).toHaveBeenCalledWith(0, 1);

    // At the bottom edge there is nowhere to move.
    store.select(2);
    await store.moveSelectedQueueItem(1);
    expect(api.queueReorder).toHaveBeenCalledTimes(1);

    // Outside the queue view J/K do nothing.
    store.openLibrary();
    await store.moveSelectedQueueItem(-1);
    expect(api.queueReorder).toHaveBeenCalledTimes(1);
    store.dispose();
  });

  it('clears the queue only after confirmation', async () => {
    const { api, store } = setup();
    await store.init();
    store.queue = makeQueue([makeTrack('v1')]);

    store.requestClearQueue();
    expect(store.confirmClearQueue).toBe(false);

    store.openQueue();
    store.requestClearQueue();
    expect(store.confirmClearQueue).toBe(true);

    store.cancelClearQueue();
    expect(store.confirmClearQueue).toBe(false);

    store.requestClearQueue();
    await store.clearQueue();
    expect(store.confirmClearQueue).toBe(false);
    expect(store.queue?.items).toHaveLength(0);
    expect(api.queueClear).toHaveBeenCalledOnce();
    store.dispose();
  });

  it('opens and closes the create playlist form', async () => {
    const { store } = setup();
    await store.init();
    store.openQueue();

    store.openCreatePlaylist();
    expect(store.createPlaylistOpen).toBe(true);
    expect(store.view).toEqual({ kind: 'library' });

    store.closeCreatePlaylist();
    expect(store.createPlaylistOpen).toBe(false);
    expect(store.createPlaylistName).toBe('');
    store.dispose();
  });

  it('opens the rename form for the open or sidebar-selected playlist', async () => {
    const { store } = setup();
    await store.init();
    await store.openPlaylist('p1');

    store.openRenamePlaylist();
    expect(store.renamePlaylistOpen).toBe(true);
    expect(store.renamePlaylistId).toBe('p1');
    expect(store.renamePlaylistName).toBe('Playlist p1');

    store.closeRenamePlaylist();
    store.openLibrary();
    store.toggleFocus();
    store.selectSidebar(1);
    store.openRenamePlaylist();
    expect(store.renamePlaylistId).toBe('p2');
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'youtube',
      id: 'p2',
      name: 'Playlist p2',
    });
    store.dispose();
  });

  it('plays the selected playlist from the view or the sidebar', async () => {
    const { api, store } = setup();
    await store.init();

    await store.playSelectedPlaylist();
    expect(api.playPlaylist).not.toHaveBeenCalled();

    await store.openPlaylist('p1');
    await store.playSelectedPlaylist();
    expect(api.playPlaylist).toHaveBeenCalledWith('p1', 'youtube');

    store.openLibrary();
    store.toggleFocus();
    store.selectSidebar(1);
    await store.playSelectedPlaylist();
    expect(api.playPlaylist).toHaveBeenLastCalledWith('p2', 'youtube');
    store.dispose();
  });

  it('retries only the selected queue download', async () => {
    const { api, store } = setup();
    await store.init();
    store.queue = makeQueue([makeTrack('v1'), makeTrack('v2')]);

    await store.retrySelected();
    expect(api.retryDownload).not.toHaveBeenCalled();

    store.openQueue();
    store.select(1);
    await store.retrySelected();
    expect(api.retryDownload).toHaveBeenCalledWith(makeTrack('v2'));
    store.dispose();
  });

  it('opens the playlist picker and adds the selected track', async () => {
    const { api, store } = setup();
    await store.init();

    store.openPlaylistPicker();
    expect(store.pickerOpen).toBe(false);

    await store.openPlaylist('p1');
    store.select(1);
    store.openPlaylistPicker();
    expect(store.pickerOpen).toBe(true);
    expect(store.pickerTrack?.track_id).toBe('v2');

    store.selectPicker(1);
    expect(await store.confirmPicker()).toBe(true);
    expect(store.pickerOpen).toBe(false);
    expect(api.addPlaylistTracks).toHaveBeenCalledWith('p2', 'youtube', ['v2']);
    store.dispose();
  });

  it('creates, edits, plays and deletes a local playlist', async () => {
    const { api, store } = setup();
    await store.init();

    expect(await store.createLocalPlaylist('Mix')).toBe(true);
    expect(store.localPlaylists).toHaveLength(1);
    const id = store.localPlaylists[0].id;

    await store.openLocalPlaylist(id);
    expect(store.view).toEqual({ kind: 'local-playlist', id, name: 'Mix' });
    expect(window.location.hash).toBe(`#/local-playlist/${id}`);

    await store.addLocalPlaylistTrack(id, makeTrack('v1'));
    await store.addLocalPlaylistTrack(id, makeTrack('v2'));
    expect(store.playlist?.tracks.map((track) => track.track_id)).toEqual(['v1', 'v2']);
    expect(store.localPlaylists[0].item_count).toBe(2);

    await store.reorderLocalPlaylistTrack(id, 0, 1);
    expect(store.playlist?.tracks.map((track) => track.track_id)).toEqual(['v2', 'v1']);
    expect(store.selection).toBe(1);

    await store.removeLocalPlaylistTrack(id, 1);
    expect(store.playlist?.tracks.map((track) => track.track_id)).toEqual(['v2']);

    await store.playLocalPlaylist(id);
    expect(api.playLocalPlaylist).toHaveBeenCalledWith(id);
    expect(store.status?.playback.current?.track_id).toBe('v2');

    await store.renameLocalPlaylist(id, 'Road trip');
    expect(api.updateLocalPlaylist).toHaveBeenCalledWith(id, 'Road trip');
    expect(store.localPlaylists[0].name).toBe('Road trip');
    expect(store.playlist?.playlist.name).toBe('Road trip');
    expect(store.view).toEqual({ kind: 'local-playlist', id, name: 'Road trip' });

    expect(await store.deleteLocalPlaylist(id)).toBe(true);
    expect(api.deleteLocalPlaylist).toHaveBeenCalledWith(id);
    expect(store.localPlaylists).toHaveLength(0);
    expect(store.view).toEqual({ kind: 'library' });
    store.dispose();
  });

  it('imports an OPML playlist and reports skipped entries', async () => {
    const { api, store } = setup();
    const imported = makePlaylistDetail(
      makePlaylist('lp9', { name: 'Imported', subtitle: 'Local playlist' }),
      [makeTrack('v1')],
    );
    api.importLocalPlaylist = vi.fn(async () => ({
      playlist: imported,
      imported: 1,
      skipped: [
        {
          title: 'Missing',
          provider: 'unknown',
          track_id: 'x',
          reason: 'unknown provider unknown',
        },
      ],
    }));
    await store.init();

    expect(await store.importLocalPlaylist('<opml/>')).toBe(true);
    expect(api.importLocalPlaylist).toHaveBeenCalledWith('<opml/>');
    expect(api.localPlaylists).toHaveBeenCalledTimes(2);
    expect(store.view).toEqual({ kind: 'local-playlist', id: 'lp9', name: 'Imported' });
    expect(store.playlist?.tracks.map((track) => track.track_id)).toEqual(['v1']);
    expect(store.toasts.at(-1)?.severity).toBe('warning');
    expect(store.toasts.at(-1)?.message).toContain('1 skipped');
    store.dispose();
  });

  it('keeps a local playlist open when the provider changes', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo(),
      makeProviderInfo({ id: 'rss', name: 'RSS', default: false }),
    ]);
    await store.createLocalPlaylist('Mix');
    const id = (await api.localPlaylists())[0].id;
    await store.openLocalPlaylist(id);

    await store.setProvider('rss');
    expect(store.activeProvider).toBe('rss');
    expect(store.view).toEqual({ kind: 'local-playlist', id, name: 'Mix' });
    store.dispose();
  });

  it('checks the like capability of each track provider', async () => {
    const { store } = setup();
    store.providers = [
      makeProviderInfo(),
      makeProviderInfo({
        id: 'rss',
        name: 'RSS',
        default: false,
        capabilities: {
          search: true,
          library: true,
          playlists: true,
          playlist_create: false,
          playlist_edit: false,
          track_like: false,
          downloads: true,
          covers: false,
        },
      }),
    ];
    expect(store.canLikeTrack(makeTrack('v1'))).toBe(true);
    expect(store.canLikeTrack(makeTrack('r1', { provider: 'rss' }))).toBe(false);
    store.status = makeStatus({ offline: true });
    expect(store.canLikeTrack(makeTrack('v1'))).toBe(false);
  });

  it('plays the preferred podcast format and opens video separately', async () => {
    const { api, store } = setup();
    api.providers = vi.fn(async () => [
      makeProviderInfo({ id: 'rss', name: 'RSS', default: true }),
    ]);
    await store.init();
    const track = makeFormattedTrack('v1');

    await store.playTrack(track);
    expect(api.playTrack).toHaveBeenCalledOnce();
    const played = vi.mocked(api.playTrack).mock.calls[0][0];
    expect(played.source?.kind).toBe('audio');
    expect(store.videoOpen).toBe(false);

    await store.playTrack(track, 'video-1080p');
    expect(store.videoOpen).toBe(true);
    expect(store.videoTrack?.track_id).toBe('v1');
    expect(store.videoFormat?.id).toBe('video-1080p');
    expect(store.videoUrl).toBe('/api/tracks/rss/v1/media?format=video-1080p');
    expect(store.videoPreparing).toBe(true);
    expect(api.playTrack).toHaveBeenCalledOnce();
    expect(api.selectFormat).not.toHaveBeenCalled();
    expect(api.pause).not.toHaveBeenCalled();
    expect(api.cacheMedia).toHaveBeenCalledWith('rss', 'v1', 'video-1080p');

    await store.finishVideoHandoff(0);
    expect(api.muteOutput).toHaveBeenCalledWith(true);
    expect(store.videoPreparing).toBe(false);
    expect(store.formatIdForDisplay(track)).toBe('video-1080p');

    await store.closeVideo();
    expect(store.videoOpen).toBe(false);
    expect(store.videoUrl).toBeNull();
    expect(api.muteOutput).toHaveBeenLastCalledWith(false);
    expect(api.selectFormat).not.toHaveBeenCalled();
    store.dispose();
  });

  it('uses the stored podcast format for default playback', async () => {
    const { store } = setup();
    await store.init();
    store.setPodcastFormat('video');
    expect(globalThis.localStorage.getItem('recvrd.podcast-format')).toBe('video');
    const track = makeFormattedTrack('v1');

    await store.playTrack(track);
    expect(store.videoOpen).toBe(true);
    expect(store.videoFormat?.id).toBe('video-1080p');
    store.dispose();
  });

  it('switches the current track to a video format and closes video first on Escape', async () => {
    const { store } = setup();
    await store.init();
    const track = makeFormattedTrack('v1');
    store.status = makeStatus({
      playback: { ...makeStatus().playback, state: 'playing', current: track },
    });
    await store.selectCurrentFormat('audio');
    expect(store.videoOpen).toBe(false);
    await store.selectCurrentFormat('video-1080p');
    expect(store.videoOpen).toBe(true);
    store.openFullPlayer();
    store.closeOverlays();
    expect(store.videoOpen).toBe(false);
    expect(store.fullPlayerOpen).toBe(true);
    store.dispose();
  });

  it('switches between audio and video formats without replaying the track', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 42,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);

    await store.selectCurrentFormat('video-1080p');
    expect(api.selectFormat).not.toHaveBeenCalled();
    expect(api.playTrack).not.toHaveBeenCalled();
    expect(store.videoOpen).toBe(true);
    expect(store.videoPreparing).toBe(true);
    expect(store.formatIdForDisplay(track)).toBe('video-1080p');
    expect(store.videoPlaying).toBe(true);
    expect(store.status?.playback.state).toBe('playing');
    expect(store.status?.playback.position_secs).toBe(42);

    await store.finishVideoHandoff(43);
    expect(api.muteOutput).toHaveBeenCalledWith(true);
    expect(store.videoPreparing).toBe(false);
    expect(store.formatIdForDisplay(track)).toBe('video-1080p');
    expect(store.currentTrack?.source?.kind).toBe('audio');
    expect(store.status?.playback.state).toBe('playing');

    store.updateVideoState(55, true);
    await store.selectCurrentFormat('audio');
    expect(api.muteOutput).toHaveBeenLastCalledWith(false);
    expect(store.videoOpen).toBe(false);
    expect(store.currentTrack?.source?.kind).toBe('audio');
    expect(api.selectFormat).not.toHaveBeenCalled();
    expect(api.playTrack).not.toHaveBeenCalled();
    store.dispose();
  });

  it('returns to audio at the video position when the dialog closes', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 10,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);

    await store.selectCurrentFormat('video-1080p');
    await store.finishVideoHandoff(10);
    store.updateVideoState(33, false);
    await store.closeVideo();
    expect(store.videoOpen).toBe(false);
    expect(api.pause).toHaveBeenCalled();
    expect(api.muteOutput).toHaveBeenLastCalledWith(false);
    expect(store.status?.playback.state).toBe('paused');
    expect(store.currentTrack?.source?.kind).toBe('audio');
    expect(api.selectFormat).not.toHaveBeenCalled();
    expect(api.playTrack).not.toHaveBeenCalled();
    store.dispose();
  });

  it('keeps the video muted until the daemon output is muted', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 10,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const pending = deferred<Status>();
    api.muteOutput = vi.fn(() => pending.promise);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);

    await store.selectCurrentFormat('video-1080p');
    const handoff = store.finishVideoHandoff(10);
    expect(store.videoPreparing).toBe(true);
    expect(store.videoSwitching).toBe(true);

    pending.resolve(initial);
    await handoff;
    expect(store.videoPreparing).toBe(false);
    expect(store.videoSwitching).toBe(false);
    expect(store.status?.playback.state).toBe('playing');
    store.dispose();
  });

  it('keeps native video controls in step with the daemon', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 10,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);
    await store.selectCurrentFormat('video-1080p');
    await store.finishVideoHandoff(10);

    await store.syncVideoTransport(false);
    expect(api.pause).toHaveBeenCalled();
    expect(store.status?.playback.state).toBe('paused');

    await store.syncVideoTransport(true);
    expect(api.resume).toHaveBeenCalled();
    expect(store.status?.playback.state).toBe('playing');

    await store.syncVideoSeek(33);
    expect(api.seek).toHaveBeenCalledWith(33);
    expect(store.status?.playback.position_secs).toBe(33);
    store.dispose();
  });

  it('fades the video audio out before closing it', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 10,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);
    const element = {
      volume: 0.5,
      paused: false,
      ended: false,
    } as unknown as HTMLVideoElement;
    store.attachVideoElement(element);

    await store.selectCurrentFormat('video-1080p');
    await store.finishVideoHandoff(10);
    element.volume = 0.5;
    const closing = store.closeVideo();
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(60);
    await closing;

    expect(store.videoOpen).toBe(false);
    expect(element.volume).toBe(0);
    expect(api.muteOutput).toHaveBeenLastCalledWith(false);
    store.dispose();
  });

  it('returns to the full player after closing video', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 10,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);
    store.openFullPlayer();
    expect(store.fullPlayerOpen).toBe(true);

    await store.selectCurrentFormat('video-1080p');
    expect(store.videoOpen).toBe(true);
    expect(store.fullPlayerOpen).toBe(false);
    await store.finishVideoHandoff(12);
    await store.closeVideo();
    expect(store.videoOpen).toBe(false);
    expect(store.fullPlayerOpen).toBe(true);
    store.dispose();
  });

  it('closes a preparing video without touching daemon playback', async () => {
    const track = makeFormattedTrack('v1');
    const initial = makeStatus({
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: track,
        position_secs: 20,
      },
    });
    const api = makeApi({}, makeQueue([track]), initial);
    const store = new AppStore(api);
    store.status = initial;
    store.queue = makeQueue([track]);

    await store.selectCurrentFormat('video-1080p');
    expect(store.videoPreparing).toBe(true);
    await store.closeVideo();
    expect(store.videoOpen).toBe(false);
    expect(store.videoPreparing).toBe(false);
    expect(api.selectFormat).not.toHaveBeenCalled();
    expect(store.status?.playback.state).toBe('playing');
    expect(store.currentTrack?.source?.kind).toBe('audio');
    store.dispose();
  });

  it('closes the video dialog when playback moves to another track', async () => {
    const { store } = setup();
    await store.init();
    const track = makeFormattedTrack('v1');
    store.status = makeStatus({
      playback: { ...makeStatus().playback, state: 'playing', current: track },
    });
    await store.selectCurrentFormat('video-1080p');
    expect(store.videoOpen).toBe(true);
    store.handleEvent({
      type: 'playback',
      playback: {
        ...makeStatus().playback,
        state: 'playing',
        current: makeTrack('v2'),
      },
    });
    expect(store.videoOpen).toBe(false);
    store.dispose();
  });

  it('closes new overlays with Escape, innermost first', async () => {
    const { store } = setup();
    await store.init();
    await store.openPlaylist('p1');
    store.select(0);
    store.openPlaylistPicker();
    expect(store.pickerOpen).toBe(true);

    store.closeOverlays();
    expect(store.pickerOpen).toBe(false);

    store.openCreatePlaylist();
    store.closeOverlays();
    expect(store.createPlaylistOpen).toBe(false);

    store.openRenamePlaylist();
    store.closeOverlays();
    expect(store.renamePlaylistOpen).toBe(false);
    store.dispose();
  });
});

describe('track likes', () => {
  it('updates every local copy before the daemon answers', async () => {
    const { api, store } = setup();
    const track = makeTrack('v1');
    store.playlist = { playlist: makePlaylist('p1'), tracks: [track] };
    store.queue = makeQueue([track]);
    store.searchResults = { tracks: [track], playlists: [] };
    store.trackDetail = makeTrackDetail(track);
    const request = deferred<{ ok: boolean }>();
    api.setTrackLike = vi.fn(() => request.promise);

    const pending = store.setTrackLike(track, true);

    expect(api.setTrackLike).toHaveBeenCalledWith('youtube', 'v1', true);
    expect(store.playlist?.tracks[0].liked).toBe(true);
    expect(store.queue?.items[0].track.liked).toBe(true);
    expect(store.searchResults?.tracks[0].liked).toBe(true);
    expect(store.trackDetail?.track.liked).toBe(true);
    expect(store.toasts).toHaveLength(0);

    request.resolve({ ok: true });
    await pending;

    expect(store.toasts.at(-1)?.message).toContain('Added');
    store.dispose();
  });

  it('rolls back every local copy when the like fails', async () => {
    const { api, store } = setup();
    const track = makeTrack('v1');
    store.playlist = { playlist: makePlaylist('p1'), tracks: [track] };
    store.queue = makeQueue([track]);
    store.searchResults = { tracks: [track], playlists: [] };
    store.trackDetail = makeTrackDetail(track);
    api.setTrackLike = vi.fn(async () => {
      throw new ApiError('like failed', 'upstream_error', 502);
    });

    const pending = store.setTrackLike(track, true);
    expect(store.playlist?.tracks[0].liked).toBe(true);

    await pending;

    expect(store.playlist?.tracks[0].liked).toBeUndefined();
    expect(store.queue?.items[0].track.liked).toBeUndefined();
    expect(store.searchResults?.tracks[0].liked).toBeUndefined();
    expect(store.trackDetail?.track.liked).toBeUndefined();
    expect(store.toasts.at(-1)?.message).toContain('like failed');
    store.dispose();
  });

  it('resolves rapid clicks to the last requested state', async () => {
    const { api, store } = setup();
    const track = makeTrack('v1');
    store.playlist = { playlist: makePlaylist('p1'), tracks: [track] };
    const first = deferred<{ ok: boolean }>();
    const second = deferred<{ ok: boolean }>();
    const requests = [first, second];
    api.setTrackLike = vi.fn(() => requests.shift()!.promise);

    const like = store.setTrackLike(track, true);
    const unlike = store.setTrackLike(track, false);

    expect(store.playlist?.tracks[0].liked).toBe(false);
    expect(api.setTrackLike).toHaveBeenCalledTimes(1);
    expect(api.setTrackLike).toHaveBeenLastCalledWith('youtube', 'v1', true);

    first.resolve({ ok: true });
    await flushMicrotasks();

    expect(store.playlist?.tracks[0].liked).toBe(false);
    expect(api.setTrackLike).toHaveBeenCalledTimes(2);
    expect(api.setTrackLike).toHaveBeenLastCalledWith('youtube', 'v1', false);

    second.resolve({ ok: true });
    await Promise.all([like, unlike]);

    expect(store.playlist?.tracks[0].liked).toBe(false);
    expect(store.toasts.at(-1)?.message).toContain('Removed');
    store.dispose();
  });

  it('rolls back to the last confirmed state when the latest click fails', async () => {
    const { api, store } = setup();
    const track = makeTrack('v1');
    store.playlist = { playlist: makePlaylist('p1'), tracks: [track] };
    const first = deferred<{ ok: boolean }>();
    const second = deferred<{ ok: boolean }>();
    const requests = [first, second];
    api.setTrackLike = vi.fn(() => requests.shift()!.promise);

    const like = store.setTrackLike(track, true);
    const unlike = store.setTrackLike(track, false);
    first.resolve({ ok: true });
    await flushMicrotasks();
    expect(api.setTrackLike).toHaveBeenLastCalledWith('youtube', 'v1', false);

    second.reject(new ApiError('unlike failed', 'upstream_error', 502));
    await Promise.all([like, unlike]);

    expect(store.playlist?.tracks[0].liked).toBe(true);
    expect(store.toasts.at(-1)?.message).toContain('unlike failed');
    store.dispose();
  });

  it('ignores a failed request when a newer click is pending', async () => {
    const { api, store } = setup();
    const track = makeTrack('v1');
    store.playlist = { playlist: makePlaylist('p1'), tracks: [track] };
    const first = deferred<{ ok: boolean }>();
    const second = deferred<{ ok: boolean }>();
    const requests = [first, second];
    api.setTrackLike = vi.fn(() => requests.shift()!.promise);

    const like = store.setTrackLike(track, true);
    const unlike = store.setTrackLike(track, false);
    first.reject(new ApiError('like failed', 'upstream_error', 502));
    await flushMicrotasks();

    expect(api.setTrackLike).toHaveBeenCalledTimes(2);
    expect(api.setTrackLike).toHaveBeenLastCalledWith('youtube', 'v1', false);
    expect(store.playlist?.tracks[0].liked).toBe(false);

    second.resolve({ ok: true });
    await Promise.all([like, unlike]);

    expect(store.playlist?.tracks[0].liked).toBe(false);
    expect(store.toasts.some((toast) => toast.message.includes('like failed'))).toBe(
      false,
    );
    expect(store.toasts.at(-1)?.message).toContain('Removed');
    store.dispose();
  });

  it('enables likes only for a signed-in provider with the capability', async () => {
    const { store } = setup();
    await store.init();
    expect(store.canLikeTracks).toBe(true);

    store.providers = [
      makeProviderInfo({
        auth: { state: 'expired', source: null, message: null },
      }),
    ];
    expect(store.canLikeTracks).toBe(false);

    store.providers = [
      makeProviderInfo({
        capabilities: {
          search: true,
          library: true,
          playlists: true,
          playlist_create: true,
          playlist_edit: true,
          track_like: false,
          downloads: true,
          covers: true,
        },
      }),
    ];
    expect(store.canLikeTracks).toBe(false);
    store.dispose();
  });
});
