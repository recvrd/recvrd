import { vi } from 'vitest';
import type { CacheScope } from '@api/CacheScope';
import type { DownloadStatus } from '@api/DownloadStatus';
import type { HistoryEntry } from '@api/HistoryEntry';
import type { MediaFormat } from '@api/MediaFormat';
import type { MediaKind } from '@api/MediaKind';
import type { Playlist } from '@api/Playlist';
import type { PlaylistDetail } from '@api/PlaylistDetail';
import type { ProviderInfo } from '@api/ProviderInfo';
import type { Queue } from '@api/Queue';
import type { RssFeed } from '@api/RssFeed';
import type { SearchResults } from '@api/SearchResults';
import type { Status } from '@api/Status';
import type { Track } from '@api/Track';
import type { TrackDetail } from '@api/TrackDetail';
import type { TrackStats } from '@api/TrackStats';
import type { RecvrdApi } from '../lib/api';
import type { EventSourceLike } from '../lib/sse';

export function makeProviderInfo(overrides: Partial<ProviderInfo> = {}): ProviderInfo {
  return {
    id: 'youtube',
    name: 'YouTube Music',
    default: true,
    capabilities: {
      search: true,
      library: true,
      playlists: true,
      playlist_create: true,
      playlist_edit: true,
      track_like: true,
      downloads: true,
      covers: true,
    },
    auth: { state: 'ok', source: '/tmp/headers.txt', message: null },
    playback: 'download',
    playback_modes: ['download'],
    ...overrides,
  };
}

export function makeTrack(id: string, overrides: Partial<Track> = {}): Track {
  return {
    provider: 'youtube',
    track_id: id,
    title: `Track ${id}`,
    artist: 'Artist',
    album: 'Album',
    duration: '3:00',
    ...overrides,
  };
}

export function makeMediaFormat(
  id: string,
  kind: MediaKind,
  overrides: Partial<MediaFormat> = {},
): MediaFormat {
  return {
    id,
    label: kind === 'video' ? 'Full HD Video' : 'Audio (MP3)',
    source: {
      url: `https://example.com/${id}.${kind === 'video' ? 'mp4' : 'mp3'}`,
      mime: kind === 'video' ? 'video/mp4' : 'audio/mpeg',
      length: 1024,
      seekable: true,
      kind,
    },
    ...overrides,
  };
}

export function makeFormattedTrack(
  id: string,
  overrides: Partial<Track> = {},
): Track {
  const audio = makeMediaFormat('audio', 'audio');
  const video = makeMediaFormat('video-1080p', 'video', { height: 1080 });
  return makeTrack(id, {
    provider: 'rss',
    source: audio.source,
    formats: [audio, video],
    ...overrides,
  });
}

export function makePlaylist(id: string, overrides: Partial<Playlist> = {}): Playlist {
  return {
    id,
    name: `Playlist ${id}`,
    subtitle: 'YouTube Music',
    ...overrides,
  };
}

export function makeLocalPlaylist(id: string, overrides: Partial<Playlist> = {}): Playlist {
  return makePlaylist(id, {
    name: `Local playlist ${id}`,
    subtitle: 'Local playlist',
    item_count: 0,
    ...overrides,
  });
}

export function makePlaylistDetail(
  playlist: Playlist,
  tracks: Track[],
): PlaylistDetail {
  return { playlist, tracks };
}

export function makeTrackDetail(
  track: Track,
  overrides: Partial<TrackDetail> = {},
): TrackDetail {
  return {
    track,
    description: `Description for ${track.title}`,
    ...overrides,
  };
}

export function makeTrackStats(
  track: Track = makeTrack('v1'),
  overrides: Partial<TrackStats> = {},
): TrackStats {
  return {
    track,
    source: {
      url: 'https://example.com/song.mp3',
      mime: 'audio/mpeg',
      length: 1024,
      seekable: true,
      kind: 'audio',
    },
    file: {
      path: '/tmp/song.mp3',
      sidecar_path: '/tmp/song.json',
      size_bytes: 1024,
      modified_unix: 1_700_000_000,
      cached: true,
    },
    audio: {
      container: 'mp3',
      codec: 'mp3',
      bitrate_kbps: 192,
      sample_rate: 44_100,
      channels: 2,
      bits_per_sample: 16,
      duration_secs: 180,
    },
    playback: {
      mode: 'download',
      state: 'stopped',
      source_kind: 'file',
      position_secs: 12.5,
      saved_position_secs: 42,
      queue_index: 0,
    },
    history: {
      play_count: 3,
      last_played_at: 1_700_000_000,
      last_completed: true,
      last_played_secs: 180,
    },
    ...overrides,
  };
}

export function makeQueue(
  tracks: Track[] = [],
  overrides: Partial<Queue> = {},
): Queue {
  return {
    items: tracks.map((track) => ({ track, download: { state: 'not_downloaded' } })),
    current: tracks.length > 0 ? 0 : null,
    repeat: 'off',
    shuffle: false,
    ...overrides,
  };
}

export function makeStatus(overrides: Partial<Status> = {}): Status {
  return {
    name: 'recvrd',
    version: '0.1.0',
    status: 'ok',
    uptime_seconds: 12,
    auth: { state: 'ok', source: '/tmp/headers.txt', message: null },
    playback: {
      state: 'stopped',
      current: null,
      position_secs: 0,
      volume: 50,
      repeat: 'off',
      shuffle: false,
    },
    queue_length: 0,
    downloads: { queued: 0, active: 0, completed: 0, retrying: 0, failed: 0 },
    offline: false,
    providers: ['youtube'],
    default_provider: 'youtube',
    ...overrides,
  };
}

export function makeSearchResults(
  tracks: Track[] = [],
  playlists: Playlist[] = [],
): SearchResults {
  return { tracks, playlists };
}

export function makeHistoryEntry(overrides: Partial<HistoryEntry> = {}): HistoryEntry {
  return {
    provider: 'youtube',
    track_id: 'v1',
    title: 'Track v1',
    artist: 'Artist',
    album: 'Album',
    duration: '3:00',
    started_at: Math.floor(Date.now() / 1000) - 3600,
    played_secs: 180,
    completed: true,
    ...overrides,
  };
}

export function makeRssFeed(overrides: Partial<RssFeed> = {}): RssFeed {
  return {
    id: '0123456789abcdef',
    url: 'https://example.com/feed.xml',
    title: 'Test Tones',
    episode_count: 2,
    last_fetched: 100n,
    ...overrides,
  };
}

export function makeApi(
  overrides: Partial<RecvrdApi> = {},
  initialQueue: Queue = makeQueue(),
  initialStatus: Status = makeStatus(),
): RecvrdApi {
  let status = initialStatus;
  let queue = initialQueue;
  let providers = [makeProviderInfo()];
  const playlists = [makePlaylist('p1'), makePlaylist('p2')];
  const localPlaylists: Playlist[] = [];
  const localTracks = new Map<string, Track[]>();
  const localDetail = (id: string): PlaylistDetail => {
    const playlist =
      localPlaylists.find((entry) => entry.id === id) ?? makeLocalPlaylist(id);
    return makePlaylistDetail(playlist, localTracks.get(id) ?? []);
  };
  const tracks = [makeTrack('v1'), makeTrack('v2')];
  const feeds = [makeRssFeed()];

  const api: RecvrdApi = {
    status: vi.fn(async () => status),
    providers: vi.fn(async () => providers),
    offline: vi.fn(async () => ({ enabled: status.offline })),
    setOffline: vi.fn(async (enabled: boolean) => {
      status = makeStatus({ ...status, offline: enabled });
      return status;
    }),
    setPlaybackMode: vi.fn(async (provider, mode) => {
      const current = providers.find((entry) => entry.id === provider) ??
        makeProviderInfo({ id: provider, name: provider, default: false });
      const updated = { ...current, playback: mode };
      providers = providers.map((entry) => (entry.id === provider ? updated : entry));
      return updated;
    }),
    playlists: vi.fn(async () => playlists),
    playlist: vi.fn(async (id: string) =>
      makePlaylistDetail(
        playlists.find((playlist) => playlist.id === id) ?? makePlaylist(id),
        tracks,
      ),
    ),
    muteOutput: vi.fn(async (_muted: boolean) => status),
    search: vi.fn(async () => makeSearchResults(tracks, playlists.slice(0, 1))),
    trackDetail: vi.fn(async (provider, trackId) =>
      makeTrackDetail(
        makeTrack(trackId, {
          provider,
          metadata: {
            channel_title: 'Test Channel',
            published_at: '2026-11-10T18:49:40.000Z',
            year: 2026,
            season_number: 1,
            episode_number: 2,
          },
        }),
      ),
    ),
    trackStats: vi.fn(async (provider, trackId) =>
      makeTrackStats(makeTrack(trackId, { provider })),
    ),
    mediaUrl: vi.fn(
      (provider, trackId, formatId) =>
        `/api/tracks/${encodeURIComponent(provider)}/${encodeURIComponent(trackId)}/media${
          formatId ? `?format=${encodeURIComponent(formatId)}` : ''
        }`,
    ),
    cacheMedia: vi.fn(async () => ({ ok: true })),
    setTrackLike: vi.fn(async () => ({ ok: true })),
    tidalLoginStatus: vi.fn(async () => ({ state: 'logged_out' as const })),
    startTidalLogin: vi.fn(async () => ({
      state: 'pending' as const,
      verification_url: 'https://link.tidal.com/ABCD',
      user_code: 'ABCD',
      expires_in_secs: 300,
    })),
    tidalLogout: vi.fn(async () => ({ state: 'logged_out' as const })),
    createPlaylist: vi.fn(async (request) => {
      const playlist = makePlaylist(`p${playlists.length + 1}`, {
        name: request.title,
        subtitle: 'Private playlist',
      });
      playlists.push(playlist);
      return playlist;
    }),
    updatePlaylist: vi.fn(async (id: string, request) => {
      const playlist = playlists.find((entry) => entry.id === id) ?? makePlaylist(id);
      playlist.name = request.title;
      return { ...playlist };
    }),
    deletePlaylist: vi.fn(async (id: string) => {
      const index = playlists.findIndex((entry) => entry.id === id);
      if (index >= 0) playlists.splice(index, 1);
      return { ok: true };
    }),
    addPlaylistTracks: vi.fn(async (_id: string, _provider: string, trackIds: string[]) => {
      const added = trackIds.map((trackId) => makeTrack(trackId));
      tracks.push(...added);
      return tracks;
    }),
    removePlaylistTracks: vi.fn(async (_id: string, indices: number[]) => {
      for (const index of [...indices].sort((a, b) => b - a)) tracks.splice(index, 1);
      return tracks;
    }),
    movePlaylistTrack: vi.fn(async (_id: string, from: number, to: number) => {
      const [moved] = tracks.splice(from, 1);
      tracks.splice(to, 0, moved);
      return tracks;
    }),
    localPlaylists: vi.fn(async () => localPlaylists),
    localPlaylist: vi.fn(async (id: string) => localDetail(id)),
    createLocalPlaylist: vi.fn(async (name: string) => {
      const playlist = makeLocalPlaylist(`local-${localPlaylists.length + 1}`, {
        name,
        item_count: 0,
      });
      localPlaylists.push(playlist);
      localTracks.set(playlist.id, []);
      return playlist;
    }),
    updateLocalPlaylist: vi.fn(async (id: string, name: string) => {
      const playlist =
        localPlaylists.find((entry) => entry.id === id) ??
        makeLocalPlaylist(id, { name });
      playlist.name = name;
      return { ...playlist };
    }),
    deleteLocalPlaylist: vi.fn(async (id: string) => {
      const index = localPlaylists.findIndex((entry) => entry.id === id);
      if (index >= 0) localPlaylists.splice(index, 1);
      localTracks.delete(id);
      return { ok: true };
    }),
    addLocalPlaylistTrack: vi.fn(async (id: string, track: Track) => {
      const list = localTracks.get(id) ?? [];
      list.push(track);
      localTracks.set(id, list);
      return localDetail(id);
    }),
    removeLocalPlaylistTrack: vi.fn(async (id: string, index: number) => {
      const list = localTracks.get(id) ?? [];
      list.splice(index, 1);
      localTracks.set(id, list);
      return localDetail(id);
    }),
    reorderLocalPlaylistTrack: vi.fn(async (id: string, from: number, to: number) => {
      const list = localTracks.get(id) ?? [];
      const [moved] = list.splice(from, 1);
      if (moved) list.splice(to, 0, moved);
      localTracks.set(id, list);
      return localDetail(id);
    }),
    playLocalPlaylist: vi.fn(async (id: string) => {
      const detail = localDetail(id);
      const current = detail.tracks[0] ?? null;
      status = makeStatus({
        playback: {
          ...status.playback,
          state: current ? 'playing' : 'stopped',
          current,
        },
      });
      queue = makeQueue(detail.tracks);
      return status;
    }),
    localPlaylistOpmlUrl: vi.fn(
      (id: string) => `/api/local-playlists/${encodeURIComponent(id)}/opml`,
    ),
    importLocalPlaylist: vi.fn(async (opml: string) => {
      const playlist = makeLocalPlaylist(`local-${localPlaylists.length + 1}`, {
        name: 'Imported playlist',
        item_count: 0,
      });
      localPlaylists.push(playlist);
      localTracks.set(playlist.id, []);
      return {
        playlist: makePlaylistDetail(playlist, []),
        imported: 0,
        skipped: opml.includes('skip') ? [{ title: 'Skipped', provider: 'x', track_id: 'y', reason: 'unknown provider x' }] : [],
      };
    }),
    queue: vi.fn(async () => queue),
    history: vi.fn(async () => []),
    playPlaylist: vi.fn(async () => {
      status = makeStatus({
        playback: {
          ...status.playback,
          state: 'playing',
          current: tracks[0],
        },
      });
      queue = makeQueue(tracks);
      return status;
    }),
    playTrack: vi.fn(async (track: Track, options?: { play?: boolean }) => {
      const play = options?.play !== false;
      status = makeStatus({
        ...status,
        playback: {
          ...status.playback,
          state: play ? 'playing' : 'paused',
          current: track,
          position_secs: play ? status.playback.position_secs : 0,
        },
      });
      return status;
    }),
    selectFormat: vi.fn(
      async (
        formatId: string,
        options?: { position_secs?: number; play?: boolean },
      ) => {
        const current = status.playback.current;
        const format = current?.formats?.find((entry) => entry.id === formatId);
        if (current && format) {
          const updated = { ...current, source: format.source };
          const state =
            options?.play === undefined
              ? status.playback.state
              : options.play
                ? 'playing'
                : 'paused';
          const position_secs =
            options?.position_secs === undefined
              ? status.playback.position_secs
              : options.position_secs;
          status = makeStatus({
            ...status,
            playback: { ...status.playback, state, current: updated, position_secs },
          });
          queue = {
            ...queue,
            items: queue.items.map((item) =>
              item.track.provider === updated.provider &&
              item.track.track_id === updated.track_id
                ? { ...item, track: updated }
                : item,
            ),
          };
        }
        return status;
      },
    ),
    queueAdd: vi.fn(async (track: Track) => {
      queue = {
        ...queue,
        items: [...queue.items, { track, download: { state: 'not_downloaded' } }],
      };
      return queue;
    }),
    queueRemove: vi.fn(async (index: number) => {
      const items = [...queue.items];
      if (index < 0 || index >= items.length) return queue;
      items.splice(index, 1);
      let current = queue.current;
      if (current !== null) {
        if (current === index) {
          current = items.length === 0 ? null : Math.min(index, items.length - 1);
        } else if (current > index) {
          current -= 1;
        }
      }
      queue = { ...queue, items, current };
      return queue;
    }),
    queueReorder: vi.fn(async (from: number, to: number) => {
      const items = [...queue.items];
      if (from === to || from < 0 || to < 0 || from >= items.length || to >= items.length) {
        return queue;
      }
      const [moved] = items.splice(from, 1);
      items.splice(to, 0, moved);
      let current = queue.current;
      if (current !== null) {
        if (current === from) current = to;
        else if (from < current && current <= to) current -= 1;
        else if (to <= current && current < from) current += 1;
      }
      queue = { ...queue, items, current };
      return queue;
    }),
    queuePlayNext: vi.fn(async () => queue),
    queueClear: vi.fn(async () => {
      queue = { ...queue, items: [], current: null };
      return queue;
    }),
    pause: vi.fn(async () => {
      status = makeStatus({
        playback: { ...status.playback, state: 'paused' },
      });
      return status;
    }),
    resume: vi.fn(async () => {
      status = makeStatus({
        playback: { ...status.playback, state: 'playing' },
      });
      return status;
    }),
    next: vi.fn(async () => status),
    previous: vi.fn(async () => status),
    setVolume: vi.fn(async (volume: number) => {
      status = makeStatus({
        playback: { ...status.playback, volume },
      });
      return status;
    }),
    seek: vi.fn(async (position_secs: number) => {
      status = makeStatus({
        playback: { ...status.playback, position_secs },
      });
      return status;
    }),
    setShuffle: vi.fn(async (shuffle: boolean) => {
      status = makeStatus({
        playback: { ...status.playback, shuffle },
      });
      return status;
    }),
    setRepeat: vi.fn(async (repeat) => {
      status = makeStatus({
        playback: { ...status.playback, repeat },
      });
      return status;
    }),
    retryDownload: vi.fn(async () => undefined),
    rssFeeds: vi.fn(async () => feeds),
    addRssFeed: vi.fn(async (url: string) => {
      const feed = makeRssFeed({ id: `feed-${feeds.length}`, url, title: 'New Feed' });
      feeds.push(feed);
      return feed;
    }),
    removeRssFeed: vi.fn(async (id: string) => {
      const index = feeds.findIndex((feed) => feed.id === id);
      if (index >= 0) feeds.splice(index, 1);
      return { ok: true };
    }),
    refreshRssFeed: vi.fn(async (id: string) => {
      const feed = feeds.find((entry) => entry.id === id) ?? makeRssFeed({ id });
      return { ...feed };
    }),
    refreshRssFeeds: vi.fn(async () => feeds),
    cache: vi.fn(async () => ({
      downloads_bytes: 1024,
      downloads_files: 2,
      covers_bytes: 512,
      covers_files: 1,
    })),
    cleanCache: vi.fn(async (scope: CacheScope) => ({
      scope,
      downloads_freed_bytes: scope === 'covers' ? 0 : 1024,
      downloads_deleted_files: scope === 'covers' ? 0 : 2,
      covers_freed_bytes: scope === 'downloads' ? 0 : 512,
      covers_deleted_files: scope === 'downloads' ? 0 : 1,
      freed_bytes: scope === 'all' ? 1536 : scope === 'downloads' ? 1024 : 512,
    })),
    ...overrides,
  };

  return api;
}

export class FakeEventSource implements EventSourceLike {
  onopen: ((event: Event) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;

  readonly url: string;
  closed = false;
  private readonly listeners = new Map<string, Array<(event: MessageEvent) => void>>();

  constructor(url: string) {
    this.url = url;
  }

  addEventListener(type: string, listener: (event: MessageEvent) => void): void {
    const listeners = this.listeners.get(type) ?? [];
    listeners.push(listener);
    this.listeners.set(type, listeners);
  }

  close(): void {
    this.closed = true;
  }

  open(): void {
    this.onopen?.(new Event('open'));
  }

  fail(): void {
    this.onerror?.(new Event('error'));
  }

  emit(event: unknown): void {
    this.onmessage?.(
      new MessageEvent('message', { data: JSON.stringify({ id: 1, event }) }),
    );
  }

  emitNamed(type: string, event: unknown): void {
    const message = new MessageEvent(type, {
      data: JSON.stringify({ id: 1, event }),
    });
    for (const listener of this.listeners.get(type) ?? []) listener(message);
  }
}

export const downloadStatus = (state: DownloadStatus['state']): DownloadStatus => {
  switch (state) {
    case 'downloading':
      return { state, progress: 40 };
    case 'retrying':
      return { state, attempt: 1 };
    case 'failed':
      return { state, message: '403' };
    default:
      return { state } as DownloadStatus;
  }
};
