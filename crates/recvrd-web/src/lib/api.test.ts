import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ApiError,
  coverUrl,
  createApi,
  durationSeconds,
  formatBytes,
  formatDuration,
  formatPlayedAt,
} from './api';
import { makeStatus, makeTrack, makeTrackStats } from '../test/fixtures';

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('cover URLs', () => {
  it('encodes the track key', () => {
    expect(coverUrl(makeTrack('abcdefghijk'))).toBe('/api/tracks/youtube/abcdefghijk/cover');
    expect(coverUrl(makeTrack('a/b c'))).toBe('/api/tracks/youtube/a%2Fb%20c/cover');
  });
});

describe('duration helpers', () => {
  it('parses mm:ss and hh:mm:ss', () => {
    expect(durationSeconds('3:05')).toBe(185);
    expect(durationSeconds('1:02:03')).toBe(3723);
    expect(durationSeconds('bad')).toBe(0);
    expect(durationSeconds('')).toBe(0);
  });

  it('formats durations', () => {
    expect(formatDuration(0)).toBe('0:00');
    expect(formatDuration(65)).toBe('1:05');
    expect(formatDuration(3723)).toBe('1:02:03');
  });

  it('formats byte counts', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1024)).toBe('1.0 KiB');
    expect(formatBytes(1536)).toBe('1.5 KiB');
    expect(formatBytes(2 * 1024 * 1024)).toBe('2.0 MiB');
  });

  it('formats relative play times', () => {
    const now = Math.floor(Date.now() / 1000);
    expect(formatPlayedAt(now)).toBe('just now');
    expect(formatPlayedAt(now - 90)).toBe('1 min ago');
    expect(formatPlayedAt(now - 45 * 60)).toBe('45 min ago');
    expect(formatPlayedAt(now - 3600)).toBe('1 hr ago');
    expect(formatPlayedAt(now - 5 * 3600)).toBe('5 hr ago');
    expect(formatPlayedAt(now - 86400)).toBe('1 day ago');
    expect(formatPlayedAt(now - 3 * 86400)).toBe('3 days ago');
  });
});

describe('api client', () => {
  it('sends JSON bodies and returns typed data', async () => {
    const fetchMock = vi.fn(async () =>
      new Response(JSON.stringify(makeStatus()), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();
    const status = await api.setVolume(75);

    expect(status.playback.volume).toBe(50);
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/volume',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ volume: 75 }),
      }),
    );
  });

  it('mutes and restores the daemon output', async () => {
    const fetchMock = vi.fn(async () =>
      new Response(JSON.stringify(makeStatus()), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await api.muteOutput(true);
    expect(fetchMock).toHaveBeenLastCalledWith(
      '/api/mute',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ muted: true }),
      }),
    );
    await api.muteOutput(false);
    expect(fetchMock).toHaveBeenLastCalledWith(
      '/api/mute',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ muted: false }),
      }),
    );
  });

  it('encodes search queries and playlist ids', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
      new Response(JSON.stringify({ tracks: [], playlists: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await api.search('lo fi & rain');
    expect(fetchMock.mock.calls[0][0]).toBe('/api/search?provider=youtube&q=lo%20fi%20%26%20rain');

    await api.playlist('VL/1');
    expect(fetchMock.mock.calls[1][0]).toBe('/api/playlists/VL%2F1?provider=youtube');

    await api.playlists();
    expect(fetchMock.mock.calls[2][0]).toBe('/api/playlists?provider=youtube');

    const providers = await api.providers();
    expect(fetchMock.mock.calls[3][0]).toBe('/api/providers');
    expect(providers).toEqual({ tracks: [], playlists: [] });
  });

  it('fetches history from /api/history', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => {
      const entry = {
        provider: 'youtube',
        track_id: 'v1',
        title: 'Track v1',
        artist: 'Artist',
        album: 'Album',
        duration: '3:00',
        started_at: 1764000000,
        played_secs: 180,
        completed: true,
      };
      return new Response(JSON.stringify([entry]), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    const history = await api.history();
    expect(fetchMock.mock.calls[0][0]).toBe('/api/history');
    expect(history).toHaveLength(1);
    expect(history[0].track_id).toBe('v1');
    expect(history[0].completed).toBe(true);
  });

  it('calls the playlist edit endpoints', async () => {
    const fetchMock = vi.fn(
      async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response('[]', {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await api.createPlaylist({ title: 'Mix', description: '', privacy: 'private' });
    expect(fetchMock.mock.calls[0][0]).toBe('/api/playlists');
    expect(fetchMock.mock.calls[0][1]).toMatchObject({ method: 'POST' });

    await api.updatePlaylist('VL/1', { title: 'New' });
    expect(fetchMock.mock.calls[1][0]).toBe('/api/playlists/VL%2F1');
    expect(fetchMock.mock.calls[1][1]).toMatchObject({ method: 'PATCH' });

    await api.deletePlaylist('VL1');
    expect(fetchMock.mock.calls[2][0]).toBe('/api/playlists/VL1');
    expect(fetchMock.mock.calls[2][1]).toMatchObject({ method: 'DELETE' });

    await api.addPlaylistTracks('VL1', 'youtube', ['v1']);
    expect(fetchMock.mock.calls[3][0]).toBe('/api/playlists/VL1/tracks');
    expect(fetchMock.mock.calls[3][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ provider: 'youtube', track_ids: ['v1'] }),
    });

    await api.removePlaylistTracks('VL1', [0]);
    expect(fetchMock.mock.calls[4][0]).toBe('/api/playlists/VL1/tracks/remove');
    expect(fetchMock.mock.calls[4][1]).toMatchObject({
      body: JSON.stringify({ indices: [0] }),
    });

    await api.movePlaylistTrack('VL1', 0, 1);
    expect(fetchMock.mock.calls[5][0]).toBe('/api/playlists/VL1/tracks/move');
    expect(fetchMock.mock.calls[5][1]).toMatchObject({
      body: JSON.stringify({ from: 0, to: 1 }),
    });
  });

  it('calls the local playlist and OPML endpoints', async () => {
    const fetchMock = vi.fn(
      async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response('[]', {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();
    const track = makeTrack('v1');

    await api.localPlaylists();
    expect(fetchMock.mock.calls[0][0]).toBe('/api/local-playlists');

    await api.localPlaylist('lp/1');
    expect(fetchMock.mock.calls[1][0]).toBe('/api/local-playlists/lp%2F1');

    await api.createLocalPlaylist('Mix');
    expect(fetchMock.mock.calls[2][0]).toBe('/api/local-playlists');
    expect(fetchMock.mock.calls[2][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ name: 'Mix' }),
    });

    await api.updateLocalPlaylist('lp1', 'New');
    expect(fetchMock.mock.calls[3][0]).toBe('/api/local-playlists/lp1');
    expect(fetchMock.mock.calls[3][1]).toMatchObject({
      method: 'PUT',
      body: JSON.stringify({ name: 'New' }),
    });

    await api.deleteLocalPlaylist('lp1');
    expect(fetchMock.mock.calls[4][0]).toBe('/api/local-playlists/lp1');
    expect(fetchMock.mock.calls[4][1]).toMatchObject({ method: 'DELETE' });

    await api.addLocalPlaylistTrack('lp1', track);
    expect(fetchMock.mock.calls[5][0]).toBe('/api/local-playlists/lp1/tracks');
    expect(fetchMock.mock.calls[5][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ track }),
    });

    await api.removeLocalPlaylistTrack('lp1', 2);
    expect(fetchMock.mock.calls[6][0]).toBe('/api/local-playlists/lp1/tracks/remove');
    expect(fetchMock.mock.calls[6][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ index: 2 }),
    });

    await api.reorderLocalPlaylistTrack('lp1', 0, 1);
    expect(fetchMock.mock.calls[7][0]).toBe('/api/local-playlists/lp1/tracks/reorder');
    expect(fetchMock.mock.calls[7][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ from: 0, to: 1 }),
    });

    await api.playLocalPlaylist('lp1');
    expect(fetchMock.mock.calls[8][0]).toBe('/api/local-playlists/lp1/play');
    expect(fetchMock.mock.calls[8][1]).toMatchObject({ method: 'POST' });

    await api.importLocalPlaylist('<opml version="2.0"/>');
    expect(fetchMock.mock.calls[9][0]).toBe('/api/local-playlists/import');
    expect(fetchMock.mock.calls[9][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ opml: '<opml version="2.0"/>' }),
    });

    expect(api.localPlaylistOpmlUrl('lp/1')).toBe('/api/local-playlists/lp%2F1/opml');
  });

  it('builds media URLs with encoded track IDs and format IDs', async () => {
    const fetchMock = vi.fn(
      async () =>
        new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();
    await api.selectFormat('video-1080p');
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/play/format',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ format_id: 'video-1080p' }),
      }),
    );
    expect(api.mediaUrl('podverse', 'a/b', 'video-1080p')).toBe(
      '/api/tracks/podverse/a%2Fb/media?format=video-1080p',
    );
    expect(api.mediaUrl('rss', 'track-1')).toBe('/api/tracks/rss/track-1/media');

    await api.cacheMedia('podverse', 'a/b', 'video-1080p');
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/tracks/podverse/a%2Fb/cache?format=video-1080p',
      expect.objectContaining({ method: 'POST', body: '{}' }),
    );
  });

  it('calls the RSS feed endpoints', async () => {
    const fetchMock = vi.fn(
      async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response('[]', {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await api.rssFeeds();
    expect(fetchMock.mock.calls[0][0]).toBe('/api/rss/feeds');

    await api.addRssFeed('https://example.com/feed.xml');
    expect(fetchMock.mock.calls[1][0]).toBe('/api/rss/feeds');
    expect(fetchMock.mock.calls[1][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ url: 'https://example.com/feed.xml' }),
    });

    await api.refreshRssFeed('0123456789abcdef');
    expect(fetchMock.mock.calls[2][0]).toBe('/api/rss/feeds/0123456789abcdef/refresh');
    expect(fetchMock.mock.calls[2][1]).toMatchObject({ method: 'POST' });

    await api.refreshRssFeeds();
    expect(fetchMock.mock.calls[3][0]).toBe('/api/rss/feeds/refresh');

    await api.removeRssFeed('0123456789abcdef');
    expect(fetchMock.mock.calls[4][0]).toBe('/api/rss/feeds/0123456789abcdef');
    expect(fetchMock.mock.calls[4][1]).toMatchObject({ method: 'DELETE' });
  });

  it('maps error envelopes to ApiError', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () =>
        new Response(
          JSON.stringify({
            error: { code: 'upstream_error', message: 'cookies expired' },
          }),
          { status: 502, headers: { 'content-type': 'application/json' } },
        ),
      ),
    );
    const api = createApi();

    await expect(api.playlists()).rejects.toMatchObject({
      name: 'ApiError',
      code: 'upstream_error',
      status: 502,
      message: 'cookies expired',
    });
  });

  it('reports network failures with a stable code', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('connection refused');
      }),
    );
    const api = createApi();

    await expect(api.status()).rejects.toMatchObject({
      name: 'ApiError',
      code: 'network_error',
    });
    await expect(api.status()).rejects.toBeInstanceOf(ApiError);
  });

  it('accepts 202 responses without a body', async () => {
    const fetchMock = vi.fn(async () => new Response(null, { status: 202 }));
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await expect(api.retryDownload(makeTrack('v1'))).resolves.toBeUndefined();
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/downloads/retry',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ provider: 'youtube', track_id: 'v1' }),
      }),
    );
  });

  it('sends a full track object when queueing', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
      new Response(JSON.stringify({ items: [], current: null, repeat: 'off', shuffle: false }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const track = makeTrack('v9');
    const api = createApi();

    await api.queueAdd(track);
    expect(fetchMock.mock.calls[0][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ track }),
    });
  });

  it('sends the position when queueing next', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
      new Response(JSON.stringify({ items: [], current: null, repeat: 'off', shuffle: false }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const track = makeTrack('v9');
    const api = createApi();

    await api.queueAdd(track, 'next');
    expect(fetchMock.mock.calls[0][1]).toMatchObject({
      method: 'POST',
      body: JSON.stringify({ track, position: 'next' }),
    });
  });

  it('requests track stats', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
      new Response(JSON.stringify(makeTrackStats()), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    const stats = await api.trackStats('youtube', 'v1');
    expect(stats.track.track_id).toBe('v1');
    expect(fetchMock.mock.calls[0][0]).toBe('/api/tracks/youtube/v1/stats');
  });

  it('reads cache sizes', async () => {
    const sizes = {
      downloads_bytes: 2048,
      downloads_files: 3,
      covers_bytes: 512,
      covers_files: 1,
    };
    const fetchMock = vi.fn(async () => new Response(JSON.stringify(sizes), { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await expect(api.cache()).resolves.toEqual(sizes);
    expect(fetchMock).toHaveBeenCalledWith('/api/cache', expect.anything());
  });

  it('posts the clean scope and returns the freed bytes', async () => {
    const result = {
      scope: 'downloads',
      downloads_freed_bytes: 2048,
      downloads_deleted_files: 3,
      covers_freed_bytes: 0,
      covers_deleted_files: 0,
      freed_bytes: 2048,
    };
    const fetchMock = vi.fn(async () => new Response(JSON.stringify(result), { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    const api = createApi();

    await expect(api.cleanCache('downloads')).resolves.toEqual(result);
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/cache/clean',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({ scope: 'downloads' }),
      }),
    );
  });
});
