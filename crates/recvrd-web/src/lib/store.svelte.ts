import type { CacheScope } from '@api/CacheScope';
import type { CacheSizes } from '@api/CacheSizes';
import type { DownloadStatus } from '@api/DownloadStatus';
import type { EventKind } from '@api/EventKind';
import type { HistoryEntry } from '@api/HistoryEntry';
import type { MediaFormat } from '@api/MediaFormat';
import type { MediaKind } from '@api/MediaKind';
import type { PlaybackMode } from '@api/PlaybackMode';
import type { Playlist } from '@api/Playlist';
import type { PlaylistDetail } from '@api/PlaylistDetail';
import type { ProviderId } from '@api/ProviderId';
import type { ProviderInfo } from '@api/ProviderInfo';
import type { Queue } from '@api/Queue';
import type { QueuePosition } from '@api/QueuePosition';
import type { RepeatMode } from '@api/RepeatMode';
import type { RssFeed } from '@api/RssFeed';
import type { SearchResults } from '@api/SearchResults';
import type { Status } from '@api/Status';
import type { Track } from '@api/Track';
import type { TrackDetail } from '@api/TrackDetail';
import type { TidalLoginStatus } from '@api/TidalLoginStatus';
import type { TrackStats } from '@api/TrackStats';
import { ApiError, createApi, describeError, downloadStatusEqual, durationSeconds, formatBytes, type RecvrdApi } from './api';
import { EventStream, type ConnectionState, type EventSourceLike } from './sse';

export type View =
  | { kind: 'library' }
  | { kind: 'playlist'; provider: ProviderId; id: string; name?: string }
  | { kind: 'local-playlist'; id: string; name?: string }
  | { kind: 'queue' }
  | { kind: 'history' };

export type ToastSeverity = 'info' | 'success' | 'warning' | 'error';

export type PlayerLayout = 'compact' | 'terminal';

export type SearchMode = 'normal' | 'add-to-playlist';

/// Which pane the keyboard drives. `main` is the library/queue view,
/// `sidebar` is the playlist list in the sidebar. Tab toggles it, and
/// Esc returns focus to the main view.
export type FocusPane = 'sidebar' | 'main';

export const PLAYER_LAYOUT_KEY = 'recvrd.player-layout';
export const LEGACY_PLAYER_LAYOUT_KEY = 'ytermusicd.player-layout';
export const VISUALIZER_KEY = 'recvrd.visualizer';
export const PODCAST_FORMAT_KEY = 'recvrd.podcast-format';
export const PROVIDER_KEY = 'recvrd.provider';
export const LEGACY_PROVIDER_KEY = 'ytermusicd.provider';

/// Fallback names for a provider that is not configured.
const PROVIDER_NAMES: Record<ProviderId, string> = {
  youtube: 'YouTube Music',
  rss: 'RSS',
  podverse: 'Podverse',
  local: 'Local files',
  tidal: 'TIDAL',
};

function isProviderId(value: string): value is ProviderId {
  return Object.hasOwn(PROVIDER_NAMES, value);
}

function playlistHash(provider: ProviderId, id: string): string {
  return `#/playlist/${encodeURIComponent(provider)}/${encodeURIComponent(id)}`;
}

/// YouTube Music playlist IDs start with `VL` and are longer than a
/// Podverse channel ID. A legacy URL or a stale list can pair one with
/// another provider. Keep the ID on YouTube.
function isYoutubePlaylistId(id: string): boolean {
  return id.startsWith('VL') && id.length > 20;
}

function resolvePlaylistProvider(provider: ProviderId, id: string): ProviderId {
  return provider !== 'youtube' && isYoutubePlaylistId(id) ? 'youtube' : provider;
}

/// Read a stored value, with the previous project name as a fallback.
function readStored(key: string, legacy: string): string | null {
  try {
    return (
      globalThis.localStorage?.getItem(key) ??
      globalThis.localStorage?.getItem(legacy) ??
      null
    );
  } catch {
    return null;
  }
}

export function readPlayerLayout(): PlayerLayout {
  return readStored(PLAYER_LAYOUT_KEY, LEGACY_PLAYER_LAYOUT_KEY) === 'terminal'
    ? 'terminal'
    : 'compact';
}

/// Read the stored provider. An unknown or missing value means the
/// default provider.
export function readProvider(providers: ProviderId[] = ['youtube']): ProviderId {
  const stored = readStored(PROVIDER_KEY, LEGACY_PROVIDER_KEY);
  if (stored && (providers as string[]).includes(stored)) return stored as ProviderId;
  return 'youtube';
}

export interface Toast {
  id: number;
  severity: ToastSeverity;
  message: string;
  action?: { label: string; run: () => void };
}

export interface StoreOptions {
  createEventSource?: (url: string) => EventSourceLike;
  toastTtlMs?: number;
  searchDebounceMs?: number;
  setTimeoutFn?: typeof setTimeout;
  clearTimeoutFn?: typeof clearTimeout;
  setIntervalFn?: typeof setInterval;
  clearIntervalFn?: typeof clearInterval;
}

/// The local like state for one track key.
interface TrackLikeState {
  provider: ProviderId;
  trackId: string;
  title: string;
  /// The last state the daemon confirmed.
  confirmed: boolean | null | undefined;
  /// The state the latest click requested.
  desired: boolean;
  /// True when a click waits for the worker.
  pending: boolean;
  running: boolean;
  done?: Promise<void>;
}

const DEFAULT_TOAST_TTL = 6000;
const DEFAULT_SEARCH_DEBOUNCE = 250;

/// Fade the video element down before removing it while the daemon audio
/// fades back in, so closing video does not click.
const VIDEO_AUDIO_FADE_MS = 40;
const VIDEO_AUDIO_FADE_STEP_MS = 4;

/// How often the playback watchdog checks for stalled events.
const PLAYBACK_WATCH_INTERVAL_MS = 1000;
/// Silence after which a playing track re-reads its position from the daemon.
const PLAYBACK_STALE_REFRESH_MS = 2000;
/// Silence before the first rebuild of a stalled event stream.
const PLAYBACK_STALE_RETRY_BASE_MS = 5000;
/// Longest silence before a rebuild. The threshold doubles after each
/// silent rebuild, up to this cap.
const PLAYBACK_STALE_RETRY_MAX_MS = 60000;
/// Highest retry count. The 60 s cap makes larger values unnecessary.
const PLAYBACK_STALE_RETRY_MAX_COUNT = 4;

export function reorderQueue(queue: Queue, from: number, to: number): Queue {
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
  return { ...queue, items, current };
}

export function removeQueueItem(queue: Queue, index: number): Queue {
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
  return { ...queue, items, current };
}

export class AppStore {
  readonly api: RecvrdApi;

  status = $state<Status | null>(null);
  /// Wall-clock time when `status.playback` was last refreshed, used to
  /// extrapolate the daemon clock without depending on UI render timing.
  playbackUpdatedAt = $state(0);
  queue = $state<Queue | null>(null);
  providers = $state<ProviderInfo[]>([]);
  activeProvider = $state<ProviderId>('youtube');
  cache = $state<CacheSizes | null>(null);
  cacheLoading = $state(false);
  playlists = $state<Playlist[]>([]);
  playlistsProvider = $state<ProviderId>('youtube');
  localPlaylists = $state<Playlist[]>([]);
  localPlaylistsLoading = $state(false);
  history = $state<HistoryEntry[] | null>(null);
  historyLoading = $state(false);
  rssFeeds = $state<RssFeed[]>([]);
  playlist = $state<PlaylistDetail | null>(null);
  playlistsLoading = $state(false);
  playlistLoading = $state(false);
  error = $state<string | null>(null);
  connection = $state<ConnectionState>('connecting');
  view = $state<View>({ kind: 'library' });
  selection = $state(0);
  filter = $state('');
  searchOpen = $state(false);
  searchQuery = $state('');
  searchResults = $state<SearchResults | null>(null);
  searchLoading = $state(false);
  searchMode = $state<SearchMode>('normal');
  searchPlaylistId = $state<string | null>(null);
  searchLocalPlaylistId = $state<string | null>(null);
  helpOpen = $state(false);
  focus = $state<FocusPane>('main');
  sidebarSelection = $state(0);
  confirmClearQueue = $state(false);
  createPlaylistOpen = $state(false);
  createPlaylistName = $state('');
  createLocalPlaylistOpen = $state(false);
  createLocalPlaylistName = $state('');
  renamePlaylistOpen = $state(false);
  renamePlaylistId = $state<string | null>(null);
  renamePlaylistName = $state('');
  pickerOpen = $state(false);
  pickerTrack = $state<Track | null>(null);
  pickerSelection = $state(0);
  toasts = $state<Toast[]>([]);
  volume = $state(50);
  playerLayout = $state<PlayerLayout>('compact');
  fullPlayerOpen = $state(false);
  videoOpen = $state(false);
  videoTrack = $state<Track | null>(null);
  videoFormat = $state<MediaFormat | null>(null);
  videoPositionSecs = $state(0);
  videoPlaying = $state(false);
  videoPreparing = $state(false);
  videoSwitching = $state(false);
  podcastFormat = $state<MediaKind>('audio');
  geekStatsOpen = $state(false);
  geekStatsLoading = $state(false);
  geekStats = $state<TrackStats | null>(null);
  geekStatsTrack = $state<Track | null>(null);
  visualizerOn = $state(readStored(VISUALIZER_KEY, VISUALIZER_KEY) === 'on');
  offlineHelpOpen = $state(false);
  tidalLogin = $state<TidalLoginStatus | null>(null);
  trackDetail = $state<TrackDetail | null>(null);
  trackDetailKey = $state<string | null>(null);
  trackDetailLoading = $state(false);

  private readonly events: EventStream;
  private readonly options: Required<Pick<StoreOptions, 'toastTtlMs' | 'searchDebounceMs'>> &
    StoreOptions;
  private readonly liveToasts = new Set<ReturnType<typeof setTimeout>>();
  private toastSeq = 0;
  private searchTimer: ReturnType<typeof setTimeout> | null = null;
  private tidalPollTimer: ReturnType<typeof setInterval> | null = null;
  private statusRefreshTimer: ReturnType<typeof setTimeout> | null = null;
  private playbackWatchTimer: ReturnType<typeof setInterval> | null = null;
  private lastPlaybackEventMs: number | null = null;
  private playbackStaleRefreshed = false;
  private playbackStaleRetried = false;
  private playbackStaleRetryCount = 0;
  /// Generation of the playback state. A status refresh applies only
  /// when this value is unchanged since the request started.
  private statusGeneration = 0;
  /// Guards against an older playlist-list response overwriting a newer one.
  private playlistsGeneration = 0;
  /// Guards against an older track-detail response overwriting a newer one.
  private trackDetailRequest = 0;
  /// The local like state for each track key.
  private readonly trackLikes = new Map<string, TrackLikeState>();
  private videoReturning = false;
  private videoElement: HTMLVideoElement | null = null;
  private fullPlayerBeforeVideo = false;
  private audioMutedForVideo = false;

  constructor(api: RecvrdApi = createApi(), options: StoreOptions = {}) {
    this.api = api;
    this.options = {
      toastTtlMs: DEFAULT_TOAST_TTL,
      searchDebounceMs: DEFAULT_SEARCH_DEBOUNCE,
      ...options,
    };
    this.playerLayout = readPlayerLayout();
    this.podcastFormat =
      readStored(PODCAST_FORMAT_KEY, PODCAST_FORMAT_KEY) === 'video' ? 'video' : 'audio';
    this.activeProvider = readProvider();
    this.events = new EventStream({
      create: options.createEventSource,
      onEvent: (event) => this.handleEvent(event),
      onState: (state) => {
        this.connection = state;
        if (state === 'online' && this.error === 'Daemon is unreachable. Is recvrd running?') {
          this.error = null;
        }
      },
      // After a reconnect (suspend resume, watchdog, or manual retry),
      // re-read status, providers, and queue. The position matches the
      // daemon, and the auth banner clears after a daemon restart
      // with a fresh cookie. A new connection starts a new watch
      // period: the old silence no longer counts against it.
      onReconnect: () => {
        this.resetPlaybackWatch();
        void this.refreshStatus();
        void this.loadProviders();
        void this.refreshQueue();
        void this.loadLocalPlaylists();
      },
      onParseError: () => this.notify('warning', 'Received a malformed event from the daemon.'),
    });
  }

  async init(): Promise<void> {
    this.events.connect();
    // Resolve the stored provider before the location, so a legacy
    // playlist URL without a provider uses the stored choice.
    await this.loadProviders();
    if (this.activeProvider === 'tidal') {
      await this.loadTidalLogin();
    }
    this.parseLocation();
    if (this.view.kind === 'playlist' && this.hasProvider(this.view.provider)) {
      this.activateProvider(this.view.provider);
    }
    await Promise.allSettled([
      this.refreshStatus(),
      this.loadPlaylists(),
      this.loadLocalPlaylists(),
      this.loadCache(),
    ]);
    if (this.view.kind === 'playlist') {
      await this.openPlaylist(this.view.id, this.view.name, this.view.provider);
    } else if (this.view.kind === 'local-playlist') {
      await this.openLocalPlaylist(this.view.id, this.view.name);
    } else if (this.view.kind === 'history') {
      await this.openHistory();
    }
  }

  dispose(): void {
    this.clearTidalPoll();
    this.events.close();
    this.clearSearchTimer();
    this.clearStatusRefreshTimer();
    this.clearPlaybackWatchTimer();
    for (const id of this.liveToasts) {
      const clear = this.options.clearTimeoutFn ?? clearTimeout;
      clear(id);
    }
    this.liveToasts.clear();
  }

  get currentTrack(): Track | null {
    return this.status?.playback.current ?? null;
  }

  get activeProviderInfo(): ProviderInfo | null {
    return this.providers.find((provider) => provider.id === this.activeProvider) ?? null;
  }

  get activeProviderName(): string {
    return this.activeProviderInfo?.name ?? 'YouTube Music';
  }

  /// The display name for one provider, even when it is not configured.
  providerLabel(provider: ProviderId): string {
    return (
      this.providers.find((info) => info.id === provider)?.name ??
      PROVIDER_NAMES[provider]
    );
  }

  private hasProvider(provider: ProviderId): boolean {
    return this.providers.some((info) => info.id === provider);
  }

  get playbackMode(): PlaybackMode | null {
    return this.activeProviderInfo?.playback ?? null;
  }

  get playbackModes(): PlaybackMode[] {
    return this.activeProviderInfo?.playback_modes ?? [];
  }

  get offline(): boolean {
    return this.status?.offline ?? false;
  }

  /// True when a track can play in the current mode. While offline,
  /// only tracks with a local cache file are available.
  trackAvailable(track: Track): boolean {
    return !this.offline || track.cached === true;
  }

  get canCreatePlaylist(): boolean {
    return !this.offline && (this.activeProviderInfo?.capabilities.playlist_create ?? true);
  }

  get isRssProvider(): boolean {
    return this.activeProvider === 'rss';
  }

  get canEditPlaylist(): boolean {
    return !this.offline && (this.activeProviderInfo?.capabilities.playlist_edit ?? true);
  }

  /// True when the active provider can set a track like, the account
  /// is signed in, and offline mode is off.
  get canLikeTracks(): boolean {
    const info = this.activeProviderInfo;
    return (
      !this.offline &&
      info?.capabilities.track_like === true &&
      info.auth.state === 'ok'
    );
  }

  /// True when one track's provider can set its like state.
  canLikeTrack(track: Track): boolean {
    if (this.offline) return false;
    const info = this.providers.find((provider) => provider.id === track.provider);
    return (
      info?.capabilities.track_like === true &&
      info.auth.state === 'ok'
    );
  }

  get canSearch(): boolean {
    return this.activeProviderInfo?.capabilities.search ?? true;
  }

  get filteredPlaylists(): Playlist[] {
    const filter = this.filter.trim().toLowerCase();
    if (!filter) return this.playlists;
    return this.playlists.filter(
      (playlist) =>
        playlist.name.toLowerCase().includes(filter) ||
        playlist.subtitle.toLowerCase().includes(filter),
    );
  }

  get filteredLocalPlaylists(): Playlist[] {
    const filter = this.filter.trim().toLowerCase();
    if (!filter) return this.localPlaylists;
    return this.localPlaylists.filter(
      (playlist) =>
        playlist.name.toLowerCase().includes(filter) ||
        playlist.subtitle.toLowerCase().includes(filter),
    );
  }

  get viewTracks(): Track[] {
    if (this.view.kind === 'playlist' || this.view.kind === 'local-playlist') {
      return this.playlist?.tracks ?? [];
    }
    if (this.view.kind === 'queue') return this.queue?.items.map((item) => item.track) ?? [];
    return [];
  }

  get selectedTrack(): Track | null {
    return this.viewTracks[this.selection] ?? null;
  }

  private sidebarEntries(): Array<{ kind: 'local' | 'provider'; playlist: Playlist }> {
    return [
      ...this.filteredLocalPlaylists.map((playlist) => ({
        kind: 'local' as const,
        playlist,
      })),
      ...this.filteredPlaylists.map((playlist) => ({
        kind: 'provider' as const,
        playlist,
      })),
    ];
  }

  private selectedSidebarEntry():
    | { kind: 'local' | 'provider'; playlist: Playlist }
    | null {
    const entries = this.sidebarEntries();
    if (entries.length === 0) return null;
    return entries[Math.max(0, Math.min(this.sidebarSelection, entries.length - 1))];
  }

  /// The playlist the sidebar selection points at, clamped to the
  /// filtered list so it stays valid when the filter changes.
  get sidebarSelectedPlaylist(): Playlist | null {
    return this.selectedSidebarEntry()?.playlist ?? null;
  }

  get searchTargetName(): string | null {
    if (this.searchLocalPlaylistId) {
      return (
        this.localPlaylists.find(
          (playlist) => playlist.id === this.searchLocalPlaylistId,
        )?.name ??
        (this.playlist?.playlist.id === this.searchLocalPlaylistId
          ? this.playlist.playlist.name
          : null)
      );
    }
    if (!this.searchPlaylistId) return null;
    return (
      this.playlists.find((playlist) => playlist.id === this.searchPlaylistId)?.name ??
      (this.playlist?.playlist.id === this.searchPlaylistId
        ? this.playlist.playlist.name
        : null)
    );
  }

  get selectionCount(): number {
    return this.viewTracks.length;
  }

  async refreshStatus(): Promise<void> {
    const generation = this.statusGeneration;
    try {
      const status = await this.api.status();
      if (this.statusGeneration !== generation) return;
      this.applyStatus(status);
    } catch (error) {
      if (this.statusGeneration !== generation) return;
      this.error = describeError(error, this.activeProviderName);
    }
  }

  async loadProviders(): Promise<void> {
    try {
      this.providers = await this.api.providers();
      const known = this.providers.map((provider) => provider.id);
      const stored = readStored(PROVIDER_KEY, LEGACY_PROVIDER_KEY);
      if (stored && (known as string[]).includes(stored)) {
        this.activeProvider = stored as ProviderId;
      } else {
        this.activeProvider =
          this.providers.find((provider) => provider.default)?.id ?? 'youtube';
      }
    } catch (error) {
      this.error = describeError(error, this.activeProviderName);
    }
  }

  /// Switch the active provider and reload the library for it.
  async setProvider(provider: ProviderId): Promise<void> {
    if (provider === this.activeProvider) return;
    this.activateProvider(provider);
    this.searchResults = null;
    this.searchQuery = '';
    // A provider playlist must not outlive its provider selection.
    // Close it before the library reloads for the new provider.
    if (this.view.kind === 'playlist') {
      this.openLibrary();
    }
    await this.loadPlaylists();
    if (provider === 'tidal') {
      await this.loadTidalLogin();
    }
  }

  /// Read the TIDAL login state. A pending login starts the
  /// status poll.
  async loadTidalLogin(): Promise<void> {
    try {
      this.tidalLogin = await this.api.tidalLoginStatus();
      this.syncTidalPoll();
    } catch (error) {
      this.report(error);
    }
  }

  /// Start a TIDAL device login. The banner shows the link and
  /// the code. The store polls until the login ends.
  async startTidalLogin(): Promise<void> {
    try {
      this.tidalLogin = await this.api.startTidalLogin();
      this.syncTidalPoll();
    } catch (error) {
      this.report(error);
      await this.loadTidalLogin();
    }
  }

  /// Log out of TIDAL and reload the provider state.
  async logoutTidal(): Promise<void> {
    try {
      this.tidalLogin = await this.api.tidalLogout();
      this.clearTidalPoll();
      await this.loadProviders();
      await this.loadPlaylists();
    } catch (error) {
      this.report(error);
    }
  }

  private syncTidalPoll(): void {
    if (this.tidalLogin?.state !== 'pending') {
      this.clearTidalPoll();
      return;
    }
    if (this.tidalPollTimer !== null) return;
    const setIntervalFn = this.options.setIntervalFn ?? setInterval;
    this.tidalPollTimer = setIntervalFn(() => {
      void this.pollTidalLogin();
    }, 2000);
  }

  private async pollTidalLogin(): Promise<void> {
    try {
      this.tidalLogin = await this.api.tidalLoginStatus();
    } catch {
      return;
    }
    if (this.tidalLogin.state === 'pending') return;
    this.clearTidalPoll();
    await this.loadProviders();
    if (this.tidalLogin.state === 'logged_in') {
      this.notify('success', 'TIDAL login complete.');
      await this.loadPlaylists();
    }
  }

  private clearTidalPoll(): void {
    if (this.tidalPollTimer === null) return;
    const clearIntervalFn = this.options.clearIntervalFn ?? clearInterval;
    clearIntervalFn(this.tidalPollTimer);
    this.tidalPollTimer = null;
  }

  private activateProvider(provider: ProviderId): void {
    this.activeProvider = provider;
    try {
      globalThis.localStorage?.setItem(PROVIDER_KEY, provider);
    } catch {
      // Ignore storage failures.
    }
  }

  /// Change the active provider's playback mode. The selector updates
  /// at once; a failed request restores the previous mode.
  async setPlaybackMode(mode: PlaybackMode): Promise<void> {
    const provider = this.activeProvider;
    const info = this.activeProviderInfo;
    if (!info || info.playback === mode) return;
    const previous = this.providers;
    this.providers = this.providers.map((entry) =>
      entry.id === provider ? { ...entry, playback: mode } : entry,
    );
    try {
      const updated = await this.api.setPlaybackMode(provider, mode);
      this.providers = this.providers.map((entry) =>
        entry.id === provider ? updated : entry,
      );
    } catch (error) {
      this.providers = previous;
      this.report(error);
    }
  }

  /// Turn the manual offline switch on or off.
  async setOffline(enabled: boolean): Promise<void> {
    if (this.offline === enabled) return;
    try {
      const status = await this.api.setOffline(enabled);
      this.status = status;
      this.playbackUpdatedAt = Date.now();
      this.searchResults = null;
      this.searchQuery = '';
      await this.loadPlaylists();
      if (this.view.kind === 'playlist') {
        await this.openPlaylist(this.view.id, this.view.name, this.view.provider);
      } else if (this.view.kind === 'local-playlist') {
        await this.loadLocalPlaylist(this.view.id);
      }
      this.notify(
        'info',
        enabled ? 'Offline mode is on. Showing cached content.' : 'Offline mode is off.',
      );
    } catch (error) {
      this.report(error);
    }
  }

  openOfflineHelp(): void {
    this.offlineHelpOpen = true;
  }

  closeOfflineHelp(): void {
    this.offlineHelpOpen = false;
  }

  async refreshQueue(): Promise<void> {
    try {
      this.queue = await this.api.queue();
    } catch (error) {
      this.report(error);
    }
  }

  async loadPlaylists(): Promise<void> {
    const provider = this.activeProvider;
    const generation = ++this.playlistsGeneration;
    if (this.playlistsProvider !== provider) {
      this.playlists = [];
      this.playlistsProvider = provider;
    }
    this.playlistsLoading = true;
    try {
      const playlists = await this.api.playlists(provider);
      if (generation !== this.playlistsGeneration) return;
      this.playlists = playlists;
      this.playlistsProvider = provider;
      if (provider === 'rss') {
        this.rssFeeds = await this.api.rssFeeds();
      }
    } catch (error) {
      if (generation !== this.playlistsGeneration) return;
      this.setLoadError(error, provider);
      this.handleAuthError(error);
    } finally {
      if (generation === this.playlistsGeneration) {
        this.playlistsLoading = false;
      }
    }
  }

  async loadLocalPlaylists(): Promise<void> {
    this.localPlaylistsLoading = true;
    try {
      this.localPlaylists = await this.api.localPlaylists();
    } catch (error) {
      this.report(error);
    } finally {
      this.localPlaylistsLoading = false;
    }
  }

  openLocalPlaylist(id: string, name?: string): Promise<void> {
    this.view = { kind: 'local-playlist', id, name };
    this.selection = 0;
    this.playlist = null;
    this.playlistLoading = true;
    this.syncLocation();
    return this.loadLocalPlaylist(id);
  }

  private async loadLocalPlaylist(id: string): Promise<void> {
    try {
      this.playlist = await this.api.localPlaylist(id);
      if (this.view.kind === 'local-playlist' && this.view.id === id) {
        this.view = { ...this.view, name: this.playlist.playlist.name };
      }
    } catch (error) {
      this.setLoadError(error);
    } finally {
      this.playlistLoading = false;
    }
  }

  async createLocalPlaylist(name: string): Promise<boolean> {
    try {
      const playlist = await this.api.createLocalPlaylist(name);
      await this.loadLocalPlaylists();
      this.notify('success', `Created “${playlist.name}”.`);
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async renameLocalPlaylist(id: string, name: string): Promise<boolean> {
    try {
      const updated = await this.api.updateLocalPlaylist(id, name);
      this.localPlaylists = this.localPlaylists.map((playlist) =>
        playlist.id === id ? { ...playlist, name: updated.name } : playlist,
      );
      if (this.playlist?.playlist.id === id) {
        this.playlist = {
          ...this.playlist,
          playlist: { ...this.playlist.playlist, name: updated.name },
        };
      }
      if (this.view.kind === 'local-playlist' && this.view.id === id) {
        this.view = { ...this.view, name: updated.name };
      }
      this.notify('success', `Renamed to “${updated.name}”.`);
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async deleteLocalPlaylist(id: string): Promise<boolean> {
    try {
      await this.api.deleteLocalPlaylist(id);
      this.localPlaylists = this.localPlaylists.filter((playlist) => playlist.id !== id);
      if (this.view.kind === 'local-playlist' && this.view.id === id) {
        this.openLibrary();
      }
      this.notify('success', 'Playlist deleted.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  private updateLocalPlaylistDetail(detail: PlaylistDetail): void {
    const id = detail.playlist.id;
    this.localPlaylists = this.localPlaylists.map((playlist) =>
      playlist.id === id
        ? { ...playlist, item_count: detail.tracks.length, name: detail.playlist.name }
        : playlist,
    );
    if (this.view.kind === 'local-playlist' && this.view.id === id) {
      this.playlist = detail;
      this.selection = Math.max(0, Math.min(this.selection, detail.tracks.length - 1));
    }
  }

  async addLocalPlaylistTrack(id: string, track: Track): Promise<boolean> {
    try {
      const detail = await this.api.addLocalPlaylistTrack(id, track);
      this.updateLocalPlaylistDetail(detail);
      this.notify('success', 'Track added to the playlist.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async removeLocalPlaylistTrack(id: string, index: number): Promise<boolean> {
    try {
      const detail = await this.api.removeLocalPlaylistTrack(id, index);
      this.updateLocalPlaylistDetail(detail);
      this.notify('success', 'Track removed from the playlist.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async reorderLocalPlaylistTrack(
    id: string,
    from: number,
    to: number,
  ): Promise<boolean> {
    try {
      const detail = await this.api.reorderLocalPlaylistTrack(id, from, to);
      this.updateLocalPlaylistDetail(detail);
      this.selection = to;
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async playLocalPlaylist(id: string): Promise<void> {
    try {
      this.applyStatus(await this.api.playLocalPlaylist(id));
      await this.refreshQueue();
      this.notify('success', 'Playing playlist.');
    } catch (error) {
      this.report(error);
    }
  }

  async importLocalPlaylist(opml: string): Promise<boolean> {
    try {
      const result = await this.api.importLocalPlaylist(opml);
      await this.loadLocalPlaylists();
      if (result.skipped.length > 0) {
        this.notify(
          'warning',
          `Imported “${result.playlist.playlist.name}” with ${result.skipped.length} skipped entries.`,
        );
      } else {
        this.notify('success', `Imported “${result.playlist.playlist.name}”.`);
      }
      this.view = {
        kind: 'local-playlist',
        id: result.playlist.playlist.id,
        name: result.playlist.playlist.name,
      };
      this.selection = 0;
      this.playlist = result.playlist;
      this.playlistLoading = false;
      this.syncLocation();
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  localPlaylistOpmlUrl(id: string): string {
    return this.api.localPlaylistOpmlUrl(id);
  }

  openCreateLocalPlaylist(): void {
    this.createLocalPlaylistOpen = true;
    this.createLocalPlaylistName = '';
  }

  closeCreateLocalPlaylist(): void {
    this.createLocalPlaylistOpen = false;
    this.createLocalPlaylistName = '';
  }

  async loadRssFeeds(): Promise<void> {
    try {
      this.rssFeeds = await this.api.rssFeeds();
    } catch (error) {
      this.report(error);
    }
  }

  async addRssFeed(url: string): Promise<boolean> {
    try {
      const feed = await this.api.addRssFeed(url);
      this.rssFeeds = [...this.rssFeeds, feed];
      await this.loadPlaylists();
      this.notify('success', `Added “${feed.title}”.`);
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async removeRssFeed(id: string): Promise<boolean> {
    try {
      await this.api.removeRssFeed(id);
      this.rssFeeds = this.rssFeeds.filter((feed) => feed.id !== id);
      if (
        this.view.kind === 'playlist' &&
        this.view.provider === 'rss' &&
        this.view.id === id
      ) {
        this.openLibrary();
      }
      await this.loadPlaylists();
      this.notify('success', 'Feed removed.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async refreshRssFeed(id: string): Promise<boolean> {
    try {
      const feed = await this.api.refreshRssFeed(id);
      this.rssFeeds = this.rssFeeds.map((known) => (known.id === id ? feed : known));
      await this.loadPlaylists();
      this.notify('success', `Refreshed “${feed.title}”.`);
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async refreshRssFeeds(): Promise<boolean> {
    try {
      this.rssFeeds = await this.api.refreshRssFeeds();
      await this.loadPlaylists();
      this.notify('success', 'Feeds refreshed.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async loadCache(): Promise<void> {
    this.cacheLoading = true;
    try {
      this.cache = await this.api.cache();
    } catch (error) {
      this.error = describeError(error, this.activeProviderName);
    } finally {
      this.cacheLoading = false;
    }
  }

  async cleanCache(scope: CacheScope): Promise<void> {
    try {
      const result = await this.api.cleanCache(scope);
      this.notify('success', `Cache cleaned: freed ${formatBytes(result.freed_bytes)}.`);
      await Promise.all([this.loadCache(), this.refreshStatus(), this.refreshQueue()]);
    } catch (error) {
      this.error = describeError(error, this.activeProviderName);
    }
  }

  openPlaylist(
    id: string,
    name?: string,
    provider: ProviderId = this.activeProvider,
  ): Promise<void> {
    const resolved = resolvePlaylistProvider(provider, id);
    this.view = { kind: 'playlist', provider: resolved, id, name };
    this.selection = 0;
    this.playlist = null;
    this.playlistLoading = true;
    this.syncLocation();
    return this.loadPlaylist(id, resolved);
  }

  /// Open a playlist from the current list with the provider that
  /// loaded the list.
  openListedPlaylist(playlist: Playlist): Promise<void> {
    return this.openPlaylist(playlist.id, playlist.name, this.playlistsProvider);
  }

  /// Play a playlist from the current list with the provider that
  /// loaded the list.
  playListedPlaylist(playlist: Playlist): Promise<void> {
    return this.playPlaylist(playlist.id, this.playlistsProvider);
  }

  private async loadPlaylist(id: string, provider: ProviderId): Promise<void> {
    provider = resolvePlaylistProvider(provider, id);
    if (
      this.view.kind === 'playlist' &&
      this.view.id === id &&
      this.view.provider !== provider
    ) {
      this.view = { ...this.view, provider };
      this.syncLocation();
    }
    if (this.providers.length > 0 && !this.hasProvider(provider)) {
      this.playlist = null;
      this.playlistLoading = false;
      this.error = `This playlist belongs to ${this.providerLabel(provider)}, which is not configured.`;
      return;
    }
    try {
      this.playlist = await this.api.playlist(id, provider);
    } catch (error) {
      this.setLoadError(error, provider);
      this.handleAuthError(error);
    } finally {
      this.playlistLoading = false;
    }
  }

  async createPlaylist(name: string): Promise<boolean> {
    try {
      const playlist = await this.api.createPlaylist({
        title: name,
        description: '',
        privacy: 'private',
      });
      await this.loadPlaylists();
      this.notify('success', `Created “${playlist.name}”.`);
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async renamePlaylist(id: string, name: string): Promise<boolean> {
    if (this.view.kind === 'local-playlist' && this.view.id === id) {
      return this.renameLocalPlaylist(id, name);
    }
    try {
      const current = this.playlists.find((playlist) => playlist.id === id);
      const updated = await this.api.updatePlaylist(id, { title: name });
      const subtitle = current?.subtitle ?? this.playlist?.playlist.subtitle ?? '';
      this.playlists = this.playlists.map((playlist) =>
        playlist.id === id ? { ...playlist, name: updated.name } : playlist,
      );
      if (this.playlist?.playlist.id === id) {
        this.playlist = {
          ...this.playlist,
          playlist: { ...this.playlist.playlist, name: updated.name, subtitle },
        };
      }
      if (
        this.view.kind === 'playlist' &&
        this.view.id === id &&
        this.view.provider === this.activeProvider
      ) {
        this.view = { ...this.view, name: updated.name };
      }
      this.notify('success', `Renamed to “${updated.name}”.`);
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async deletePlaylist(id: string): Promise<boolean> {
    if (this.view.kind === 'local-playlist' && this.view.id === id) {
      return this.deleteLocalPlaylist(id);
    }
    try {
      await this.api.deletePlaylist(id);
      this.playlists = this.playlists.filter((playlist) => playlist.id !== id);
      if (
        this.view.kind === 'playlist' &&
        this.view.id === id &&
        this.view.provider === this.activeProvider
      ) {
        this.openLibrary();
      }
      this.notify('success', 'Playlist deleted.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async addPlaylistTracks(id: string, provider: ProviderId, trackIds: string[]): Promise<boolean> {
    try {
      const tracks = await this.api.addPlaylistTracks(id, provider, trackIds);
      if (this.playlist?.playlist.id === id) {
        this.playlist = { ...this.playlist, tracks };
      }
      this.notify(
        'success',
        trackIds.length === 1
          ? 'Track added to the playlist.'
          : `${trackIds.length} tracks added to the playlist.`,
      );
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async removePlaylistTrack(id: string, index: number): Promise<boolean> {
    try {
      const tracks = await this.api.removePlaylistTracks(id, [index]);
      if (this.playlist?.playlist.id === id) {
        this.playlist = { ...this.playlist, tracks };
        this.selection = Math.max(0, Math.min(this.selection, tracks.length - 1));
      }
      this.notify('success', 'Track removed from the playlist.');
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  async movePlaylistTrack(id: string, from: number, to: number): Promise<boolean> {
    try {
      const tracks = await this.api.movePlaylistTrack(id, from, to);
      if (this.playlist?.playlist.id === id) {
        this.playlist = { ...this.playlist, tracks };
        this.selection = to;
      }
      return true;
    } catch (error) {
      this.report(error);
      return false;
    }
  }

  openLibrary(): void {
    this.view = { kind: 'library' };
    this.selection = 0;
    this.playlist = null;
    this.syncLocation();
  }

  openQueue(): void {
    this.view = { kind: 'queue' };
    this.selection = 0;
    this.syncLocation();
  }

  async openHistory(): Promise<void> {
    this.view = { kind: 'history' };
    this.selection = 0;
    this.syncLocation();
    await this.loadHistory();
  }

  async loadHistory(): Promise<void> {
    this.historyLoading = true;
    try {
      this.history = await this.api.history();
    } catch (error) {
      this.report(error);
    } finally {
      this.historyLoading = false;
    }
  }

  setFilter(filter: string): void {
    this.filter = filter;
  }

  select(index: number): void {
    if (this.focus === 'sidebar') {
      this.selectSidebar(index);
      return;
    }
    const count = this.selectionCount;
    if (count === 0) {
      this.selection = 0;
      return;
    }
    this.selection = Math.max(0, Math.min(index, count - 1));
  }

  selectSidebar(index: number): void {
    const count = this.filteredLocalPlaylists.length + this.filteredPlaylists.length;
    if (count === 0) {
      this.sidebarSelection = 0;
      return;
    }
    this.sidebarSelection = Math.max(0, Math.min(index, count - 1));
  }

  toggleFocus(): void {
    this.focus = this.focus === 'sidebar' ? 'main' : 'sidebar';
  }

  moveSelection(delta: number): void {
    if (this.focus === 'sidebar') {
      this.selectSidebar(this.sidebarSelection + delta);
      return;
    }
    this.select(this.selection + delta);
  }

  selectFirst(): void {
    if (this.focus === 'sidebar') {
      this.selectSidebar(0);
      return;
    }
    this.select(0);
  }

  selectLast(): void {
    if (this.focus === 'sidebar') {
      this.selectSidebar(
        this.filteredLocalPlaylists.length + this.filteredPlaylists.length - 1,
      );
      return;
    }
    this.select(this.selectionCount - 1);
  }

  halfPage(direction: 1 | -1, rows = 8): void {
    this.moveSelection(direction * rows);
  }

  async playSelected(): Promise<void> {
    if (this.focus === 'sidebar') {
      const entry = this.selectedSidebarEntry();
      if (!entry) return;
      if (entry.kind === 'local') {
        await this.openLocalPlaylist(entry.playlist.id, entry.playlist.name);
      } else {
        await this.openListedPlaylist(entry.playlist);
      }
      return;
    }
    if (this.view.kind === 'queue') {
      await this.playIndex(this.selection);
      return;
    }
    const track = this.selectedTrack;
    if (track) await this.playTrack(track);
  }

  /// Play the playlist the keyboard points at: the sidebar-selected
  /// playlist when the sidebar has focus, otherwise the open playlist
  /// view. Anywhere else there is no selected playlist, so this is a
  /// no-op (the library cards have no keyboard selection).
  async playSelectedPlaylist(): Promise<void> {
    if (this.focus === 'sidebar') {
      const entry = this.selectedSidebarEntry();
      if (!entry) return;
      if (entry.kind === 'local') {
        await this.playLocalPlaylist(entry.playlist.id);
      } else {
        await this.playListedPlaylist(entry.playlist);
      }
      return;
    }
    if (this.view.kind === 'playlist') {
      await this.playPlaylist(this.view.id, this.view.provider);
    } else if (this.view.kind === 'local-playlist') {
      await this.playLocalPlaylist(this.view.id);
    }
  }

  /// Return the format whose source matches the track source.
  selectedFormatId(track: Track): string | null {
    const formats = track.formats ?? [];
    if (formats.length === 0) return null;
    const source = track.source;
    if (!source) return formats[0].id;
    const match = formats.find(
      (format) =>
        format.source.url === source.url && format.source.kind === source.kind,
    );
    return match?.id ?? formats[0].id;
  }

  /// Select the format for the preferred kind, or a synthetic video format.
  formatForTrack(track: Track, formatId?: string): MediaFormat | null {
    const formats = track.formats ?? [];
    if (formatId) {
      return formats.find((format) => format.id === formatId) ?? null;
    }
    if (formats.length > 0) {
      return (
        formats.find((format) => format.source.kind === this.podcastFormat) ??
        formats[0]
      );
    }
    if (track.source?.kind === 'video') {
      return { id: '', label: 'Video', source: track.source };
    }
    return null;
  }

  get videoUrl(): string | null {
    if (!this.videoTrack || !this.videoFormat) return null;
    return this.api.mediaUrl(
      this.videoTrack.provider,
      this.videoTrack.track_id,
      this.videoFormat.id || undefined,
    );
  }

  formatIdForDisplay(track: Track): string | null {
    if (
      this.videoOpen &&
      this.videoTrack?.provider === track.provider &&
      this.videoTrack?.track_id === track.track_id &&
      this.videoFormat
    ) {
      return this.videoFormat.id || this.selectedFormatId(track);
    }
    return this.selectedFormatId(track);
  }

  get isVideoReturning(): boolean {
    return this.videoReturning;
  }

  attachVideoElement(element: HTMLVideoElement | null): void {
    this.videoElement = element;
  }

  private currentVideoPosition(): number {
    const element = this.videoElement;
    return element && Number.isFinite(element.currentTime)
      ? element.currentTime
      : this.videoPositionSecs;
  }

  private currentVideoPlaying(): boolean {
    const element = this.videoElement;
    return element ? !element.paused && !element.ended : this.videoPlaying;
  }

  get currentMediaFormat(): MediaFormat | null {
    const track = this.currentTrack;
    if (!track) return null;
    return this.formatForTrack(track, this.selectedFormatId(track) ?? undefined);
  }

  get currentIsVideo(): boolean {
    return this.currentMediaFormat?.source.kind === 'video';
  }

  async playTrack(track: Track, formatId?: string): Promise<void> {
    const formats = track.formats ?? [];
    if (formatId && !formats.some((format) => format.id === formatId)) {
      this.notify('error', `Unknown media format ${formatId}.`);
      return;
    }
    const format = this.formatForTrack(track, formatId);
    const current = this.currentTrack;
    if (
      current &&
      current.provider === track.provider &&
      current.track_id === track.track_id &&
      format?.id &&
      formats.length > 0 &&
      this.selectedFormatId(current) !== format.id
    ) {
      await this.selectCurrentFormat(format.id);
      return;
    }
    if (format?.source.kind === 'video') {
      const audioFormat = formats.find(
        (entry) => entry.source.kind === 'audio',
      );
      if (audioFormat) {
        const audioTrack =
          formats.length > 0 ? { ...track, source: audioFormat.source } : track;
        try {
          this.hideVideo();
          this.applyStatus(await this.api.playTrack(audioTrack));
          await this.refreshQueue();
          const opened = this.currentTrack ?? audioTrack;
          const openedFormat =
            opened.formats?.find((entry) => entry.id === format.id) ?? format;
          this.prepareVideo(opened, openedFormat);
        } catch (error) {
          this.report(error);
        }
        return;
      }
      const selected =
        formats.length > 0 ? { ...track, source: format.source } : track;
      try {
        this.hideVideo();
        this.applyStatus(await this.api.playTrack(selected, { play: false }));
        await this.refreshQueue();
        const opened = this.currentTrack ?? selected;
        const openedFormat =
          opened.formats?.find((entry) => entry.id === format.id) ?? format;
        await this.openVideo(opened, openedFormat, 0, true);
      } catch (error) {
        this.report(error);
      }
      return;
    }
    const selected =
      format && formats.length > 0 ? { ...track, source: format.source } : track;
    try {
      this.hideVideo();
      this.applyStatus(await this.api.playTrack(selected));
      await this.refreshQueue();
    } catch (error) {
      this.report(error);
    }
  }

  private cacheVideoMedia(track: Track, format: MediaFormat): void {
    const provider = this.providers.find((entry) => entry.id === track.provider);
    if (
      !this.offline &&
      provider &&
      provider.playback !== 'stream' &&
      track.provider !== 'local' &&
      track.provider !== 'tidal'
    ) {
      void this.api
        .cacheMedia(track.provider, track.track_id, format.id || undefined)
        .catch((error) => this.report(error));
    }
  }

  private prepareVideo(track: Track, format: MediaFormat): void {
    this.videoTrack = track;
    this.videoFormat = format;
    this.videoOpen = true;
    this.fullPlayerBeforeVideo =
      this.fullPlayerBeforeVideo || this.fullPlayerOpen;
    this.fullPlayerOpen = false;
    this.videoPreparing = true;
    this.videoSwitching = false;
    this.audioMutedForVideo = false;
    this.videoPositionSecs = this.status?.playback.position_secs ?? 0;
    this.videoPlaying = this.status?.playback.state === 'playing';
    this.cacheVideoMedia(track, format);
  }

  async openVideo(
    track: Track,
    format: MediaFormat,
    position?: number,
    playing?: boolean,
  ): Promise<void> {
    const current = this.currentTrack;
    const sameTrack =
      current?.provider === track.provider &&
      current?.track_id === track.track_id;
    this.videoTrack = track;
    this.videoFormat = format;
    this.videoOpen = true;
    this.videoPreparing = false;
    this.videoSwitching = false;
    this.audioMutedForVideo = false;
    this.fullPlayerBeforeVideo =
      this.fullPlayerBeforeVideo || this.fullPlayerOpen;
    this.fullPlayerOpen = false;
    this.videoPositionSecs =
      position ?? (sameTrack ? (this.status?.playback.position_secs ?? 0) : 0);
    this.videoPlaying =
      playing ??
      (sameTrack && this.status?.playback.state === 'playing');
    this.cacheVideoMedia(track, format);
  }

  private hideVideo(): void {
    this.videoOpen = false;
    this.videoTrack = null;
    this.videoFormat = null;
    this.videoPreparing = false;
    this.videoSwitching = false;
    this.audioMutedForVideo = false;
    if (this.fullPlayerBeforeVideo) {
      this.fullPlayerOpen = true;
      this.fullPlayerBeforeVideo = false;
    }
  }

  /// Swap audio playback to the prepared video element once it is
  /// synchronized with the daemon audio. The daemon audio stays on the
  /// same clock but becomes silent while the video audio plays.
  async finishVideoHandoff(position: number): Promise<void> {
    if (!this.videoOpen || !this.videoPreparing || this.videoSwitching) return;
    const track = this.videoTrack;
    const format = this.videoFormat;
    if (!track || !format) return;
    const shouldPlay = this.currentVideoPlaying();
    this.videoSwitching = true;
    this.videoPlaying = shouldPlay;
    this.videoPositionSecs = position;
    try {
      const status = await this.api.muteOutput(true);
      if (
        !this.videoOpen ||
        this.videoFormat?.id !== format.id ||
        this.videoTrack?.provider !== track.provider ||
        this.videoTrack?.track_id !== track.track_id
      ) {
        void this.api.muteOutput(false).catch(() => {});
        return;
      }
      this.audioMutedForVideo = true;
      this.applyStatus(status);
      this.videoPlaying = shouldPlay;
      this.videoPreparing = false;
    } catch (error) {
      this.report(error);
      void this.api.muteOutput(false).catch(() => {});
      this.hideVideo();
    } finally {
      this.videoSwitching = false;
    }
  }

  private async fadeVideoAudioOut(): Promise<void> {
    const element = this.videoElement;
    if (!element || element.paused || element.ended) return;
    let current = 0;
    try {
      current = Number.isFinite(element.volume) ? element.volume : 0;
    } catch {
      return;
    }
    if (current <= 0) return;
    const steps = Math.max(
      1,
      Math.round(VIDEO_AUDIO_FADE_MS / VIDEO_AUDIO_FADE_STEP_MS),
    );
    const delay = VIDEO_AUDIO_FADE_MS / steps;
    const timeout = this.options.setTimeoutFn ?? setTimeout;
    for (let step = 1; step <= steps; step += 1) {
      try {
        element.volume = Math.max(0, current * (1 - step / steps));
      } catch {
        return;
      }
      await new Promise<void>((resolve) => timeout(resolve, delay));
    }
  }

  private async returnToAudio(
    formatId: string,
    position: number,
    playing: boolean,
  ): Promise<void> {
    if (this.videoReturning || this.videoSwitching) return;
    this.videoReturning = true;
    const videoAudible =
      this.audioMutedForVideo &&
      this.videoElement !== null &&
      !this.videoElement.paused &&
      !this.videoElement.ended;
    try {
      const track = this.currentTrack;
      const selected = track ? this.selectedFormatId(track) : null;
      let status: Status;
      if (this.currentIsVideo) {
        status = await this.api.selectFormat(formatId, {
          position_secs: position,
          play: playing,
        });
      } else if (selected && selected !== formatId) {
        await this.api.muteOutput(false);
        status = await this.api.selectFormat(formatId, {
          position_secs: position,
          play: playing,
        });
      } else {
        if (playing && this.status?.playback.state !== 'playing') {
          await this.api.resume();
        } else if (!playing && this.status?.playback.state === 'playing') {
          await this.api.pause();
        }
        status = await this.api.muteOutput(false);
      }
      this.audioMutedForVideo = false;
      if (videoAudible) await this.fadeVideoAudioOut();
      this.hideVideo();
      this.applyStatus(status);
      await this.refreshQueue();
    } catch (error) {
      this.report(error);
    } finally {
      this.videoReturning = false;
    }
  }

  /// Keep the daemon transport aligned with native video controls.
  async syncVideoTransport(playing: boolean): Promise<void> {
    if (
      !this.videoOpen ||
      this.videoPreparing ||
      this.videoSwitching ||
      this.videoReturning ||
      this.currentIsVideo
    ) {
      return;
    }
    const state = this.status?.playback.state;
    try {
      if (playing && state !== 'playing') {
        this.applyStatus(await this.api.resume());
      } else if (!playing && state === 'playing') {
        this.applyStatus(await this.api.pause());
      }
    } catch (error) {
      this.report(error);
    }
  }

  async syncVideoSeek(position: number): Promise<void> {
    if (
      !this.videoOpen ||
      this.videoPreparing ||
      this.videoSwitching ||
      this.videoReturning ||
      this.currentIsVideo ||
      !this.audioMutedForVideo
    ) {
      return;
    }
    try {
      this.applyStatus(await this.api.seek(position));
    } catch (error) {
      this.report(error);
    }
  }

  /// Close the video dialog and return to the audio format at the same
  /// position. A preparing video closes immediately because the daemon
  /// audio never stopped.
  private async switchOpenVideoFormat(formatId: string): Promise<void> {
    const track = this.currentTrack;
    if (!track) return;
    const format = track.formats?.find((entry) => entry.id === formatId);
    if (!format) return;
    const position = this.currentVideoPosition();
    const playing = this.currentVideoPlaying();
    try {
      if (this.audioMutedForVideo) {
        const status = await this.api.muteOutput(false);
        this.audioMutedForVideo = false;
        this.applyStatus(status);
      }
      this.videoTrack = track;
      this.videoFormat = format;
      this.videoPreparing = true;
      this.videoSwitching = false;
      this.videoPositionSecs = position;
      this.videoPlaying = playing;
      this.cacheVideoMedia(track, format);
    } catch (error) {
      this.report(error);
    }
  }

  async closeVideo(): Promise<void> {
    if (!this.videoOpen) return;
    if (this.videoPreparing) {
      this.hideVideo();
      return;
    }
    const track = this.currentTrack;
    if (!track) {
      this.hideVideo();
      return;
    }
    const selectedId = this.selectedFormatId(track);
    const selected = track.formats?.find((entry) => entry.id === selectedId);
    const audio =
      selected?.source.kind === 'audio'
        ? selected
        : track.formats?.find((entry) => entry.source.kind === 'audio');
    if (audio) {
      await this.returnToAudio(
        audio.id,
        this.currentVideoPosition(),
        this.currentVideoPlaying(),
      );
      return;
    }
    this.hideVideo();
  }

  updateVideoState(position: number, playing: boolean): void {
    this.videoPositionSecs =
      Number.isFinite(position) && position > 0 ? position : 0;
    this.videoPlaying = playing;
  }

  /// Finish a video track and advance the daemon queue.
  videoEnded(): void {
    if (this.videoPreparing || this.videoSwitching || this.videoReturning) return;
    const videoTrack = this.videoTrack;
    const current = this.currentTrack;
    if (
      !videoTrack ||
      !current ||
      current.provider !== videoTrack.provider ||
      current.track_id !== videoTrack.track_id
    ) {
      this.hideVideo();
      return;
    }
    this.hideVideo();
    void (async () => {
      try {
        this.applyStatus(await this.api.muteOutput(false));
        const after = this.currentTrack;
        if (
          after &&
          after.provider === videoTrack.provider &&
          after.track_id === videoTrack.track_id
        ) {
          this.applyStatus(await this.api.next());
        }
        await this.refreshQueue();
      } catch (error) {
        this.report(error);
      }
    })();
  }

  /// Reopen the video dialog when the current track is already on a
  /// video format.
  showVideo(): void {
    const track = this.currentTrack;
    const format = this.currentMediaFormat;
    if (track && format?.source.kind === 'video') {
      void this.openVideo(track, format);
    }
  }

  setPodcastFormat(kind: MediaKind): void {
    this.podcastFormat = kind;
    try {
      globalThis.localStorage?.setItem(PODCAST_FORMAT_KEY, kind);
    } catch {
      // Storage can be denied.
    }
  }

  private async applyFormatSelection(
    formatId: string,
    position?: number,
    play?: boolean,
  ): Promise<void> {
    const options =
      position !== undefined || play !== undefined
        ? {
            ...(position !== undefined ? { position_secs: position } : {}),
            ...(play !== undefined ? { play } : {}),
          }
        : undefined;
    try {
      this.applyStatus(await this.api.selectFormat(formatId, options));
      await this.refreshQueue();
    } catch (error) {
      this.report(error);
    }
  }

  async selectCurrentFormat(formatId: string): Promise<void> {
    const track = this.currentTrack;
    if (!track) return;
    const format = track.formats?.find((entry) => entry.id === formatId);
    if (!format) return;
    if (format.source.kind === 'video') {
      if (this.videoOpen && this.videoPreparing) {
        if (this.videoFormat?.id === formatId) return;
        this.videoFormat = format;
        this.videoPositionSecs = this.status?.playback.position_secs ?? 0;
        this.videoPlaying = this.status?.playback.state === 'playing';
        this.videoSwitching = false;
        this.cacheVideoMedia(track, format);
        return;
      }
      if (this.videoOpen && !this.videoPreparing) {
        if (this.videoFormat?.id === formatId) return;
        await this.switchOpenVideoFormat(formatId);
        return;
      }
      this.prepareVideo(track, format);
      return;
    }
    if (this.videoOpen) {
      if (this.videoPreparing) {
        const updated = this.currentTrack ?? track;
        this.hideVideo();
        if (this.selectedFormatId(updated) !== formatId) {
          await this.applyFormatSelection(formatId);
        }
        return;
      }
      await this.returnToAudio(
        formatId,
        this.currentVideoPosition(),
        this.currentVideoPlaying(),
      );
      return;
    }
    if (this.selectedFormatId(track) === formatId) return;
    await this.applyFormatSelection(formatId);
  }

  async playPlaylist(
    id: string,
    provider: ProviderId = this.activeProvider,
  ): Promise<void> {
    try {
      this.applyStatus(await this.api.playPlaylist(id, provider));
      await this.refreshQueue();
      this.notify('success', 'Playing playlist.');
    } catch (error) {
      this.report(error);
    }
  }

  async playIndex(index: number): Promise<void> {
    if (!this.queue) return;
    const track = this.queue.items[index]?.track;
    if (track) {
      await this.playTrack(track, this.selectedFormatId(track) ?? undefined);
      this.selection = index;
    }
  }

  async queueTrack(track: Track, position?: QueuePosition): Promise<void> {
    try {
      this.queue = await this.api.queueAdd(track, position);
      this.notify(
        'info',
        position === 'next'
          ? `Queued “${track.title}” next.`
          : `Queued “${track.title}”.`,
      );
    } catch (error) {
      this.report(error);
    }
  }

  async queueNextTrack(track: Track): Promise<void> {
    await this.queueTrack(track, 'next');
  }

  async queueSelected(): Promise<void> {
    const track = this.selectedTrack;
    if (track) await this.queueTrack(track);
  }

  async togglePlayback(): Promise<void> {
    const playback = this.status?.playback;
    if (!playback) return;
    if (playback.state === 'stopped' && !playback.current) return;
    const wasPlaying = playback.state === 'playing';
    this.patchPlayback({ state: wasPlaying ? 'paused' : 'playing' });
    try {
      this.applyStatus(wasPlaying ? await this.api.pause() : await this.api.resume());
    } catch (error) {
      this.patchPlayback({ state: playback.state });
      this.report(error);
    }
  }

  async next(): Promise<void> {
    try {
      this.applyStatus(await this.api.next());
      await this.refreshQueue();
    } catch (error) {
      this.report(error);
    }
  }

  async previous(): Promise<void> {
    try {
      this.applyStatus(await this.api.previous());
      await this.refreshQueue();
    } catch (error) {
      this.report(error);
    }
  }

  async setVolume(volume: number): Promise<void> {
    const previous = this.volume;
    const clamped = Math.max(0, Math.min(100, Math.round(volume)));
    this.volume = clamped;
    this.patchPlayback({ volume: clamped });
    try {
      this.applyStatus(await this.api.setVolume(clamped));
    } catch (error) {
      this.volume = previous;
      this.patchPlayback({ volume: previous });
      this.report(error);
    }
  }

  async seek(positionSecs: number): Promise<void> {
    const previous = this.status?.playback.position_secs ?? 0;
    this.patchPlayback({ position_secs: positionSecs });
    try {
      this.applyStatus(await this.api.seek(positionSecs));
    } catch (error) {
      this.patchPlayback({ position_secs: previous });
      this.report(error);
    }
  }

  async toggleShuffle(): Promise<void> {
    const current = this.status?.playback.shuffle ?? false;
    this.patchPlayback({ shuffle: !current });
    try {
      this.applyStatus(await this.api.setShuffle(!current));
    } catch (error) {
      this.patchPlayback({ shuffle: current });
      this.report(error);
    }
  }

  async cycleRepeat(): Promise<void> {
    const current = this.status?.playback.repeat ?? 'off';
    const next: RepeatMode = current === 'off' ? 'all' : current === 'all' ? 'one' : 'off';
    this.patchPlayback({ repeat: next });
    try {
      this.applyStatus(await this.api.setRepeat(next));
    } catch (error) {
      this.patchPlayback({ repeat: current });
      this.report(error);
    }
  }

  async adjustVolume(delta: number): Promise<void> {
    await this.setVolume(this.volume + delta);
  }

  /// Seek relative to the current position, clamped to [0, duration]
  /// like the TUI. No-ops when nothing is playing. When the duration
  /// is unknown (unparseable), only the lower bound applies.
  async seekRelative(deltaSecs: number): Promise<void> {
    const track = this.currentTrack;
    if (!track) return;
    const position = this.status?.playback.position_secs ?? 0;
    const duration = durationSeconds(track.duration);
    let target = position + deltaSecs;
    if (duration > 0) target = Math.min(target, duration);
    await this.seek(Math.max(0, target));
  }

  /// Cycle to the next provider, like the TUI. With one provider there
  /// is nothing to switch to.
  async cycleProvider(): Promise<void> {
    if (this.providers.length < 2) {
      this.notify('info', `${this.activeProviderName} is the only provider.`);
      return;
    }
    const current = this.providers.findIndex(
      (provider) => provider.id === this.activeProvider,
    );
    const next = this.providers[(current + 1) % this.providers.length];
    await this.setProvider(next.id);
  }

  async reorderQueue(from: number, to: number): Promise<void> {
    if (!this.queue) return;
    const previous = this.queue;
    this.queue = reorderQueue(previous, from, to);
    try {
      this.queue = await this.api.queueReorder(from, to);
    } catch (error) {
      this.queue = previous;
      this.report(error);
    }
  }

  async removeQueueIndex(index: number): Promise<void> {
    if (!this.queue) return;
    const previous = this.queue;
    this.queue = removeQueueItem(previous, index);
    this.selection = Math.max(0, Math.min(this.selection, this.queue.items.length - 1));
    try {
      this.queue = await this.api.queueRemove(index);
    } catch (error) {
      this.queue = previous;
      this.report(error);
    }
  }

  async playNext(index: number): Promise<void> {
    if (!this.queue) return;
    const previous = this.queue;
    try {
      this.queue = await this.api.queuePlayNext(index);
    } catch (error) {
      this.queue = previous;
      this.report(error);
    }
  }

  async clearQueue(): Promise<void> {
    if (!this.queue) return;
    const previous = this.queue;
    this.queue = { ...previous, items: [], current: null };
    this.selection = 0;
    this.confirmClearQueue = false;
    try {
      this.queue = await this.api.queueClear();
    } catch (error) {
      this.queue = previous;
      this.report(error);
    }
  }

  /// Arm the clear-queue confirmation. Queue view only, like the TUI,
  /// and only when there is something to clear.
  requestClearQueue(): void {
    if (this.view.kind !== 'queue') return;
    if ((this.queue?.items.length ?? 0) === 0) return;
    this.confirmClearQueue = true;
  }

  cancelClearQueue(): void {
    this.confirmClearQueue = false;
  }

  /// Move the selected queue item, following the issue (queue only;
  /// the TUI also moves playlist tracks, but the web keeps J/K to the
  /// queue). The selection follows the moved item.
  async moveSelectedQueueItem(delta: number): Promise<void> {
    if (this.view.kind !== 'queue' || !this.queue) return;
    const to = this.selection + delta;
    if (to < 0 || to >= this.queue.items.length) return;
    await this.reorderQueue(this.selection, to);
    this.selection = to;
  }

  async retryDownload(track: Track): Promise<void> {
    try {
      await this.api.retryDownload(track);
      this.notify('success', 'Download queued for retry.');
    } catch (error) {
      this.report(error);
    }
  }

  /// Set the like state of one track on the provider. The local copies
  /// update first. The request runs in the background. A rapid click
  /// replaces the pending state. A failure rolls back to the last state
  /// the daemon confirmed.
  setTrackLike(track: Track, liked: boolean): Promise<void> {
    const key = `${track.provider}:${track.track_id}`;
    let state = this.trackLikes.get(key);
    if (!state) {
      state = {
        provider: track.provider,
        trackId: track.track_id,
        title: track.title,
        confirmed: track.liked,
        desired: liked,
        pending: true,
        running: false,
      };
      this.trackLikes.set(key, state);
    } else {
      state.title = track.title;
      state.desired = liked;
      state.pending = true;
    }
    this.applyTrackLike(track.provider, track.track_id, liked);
    if (state.running) return state.done ?? Promise.resolve();
    if (state.desired === state.confirmed) {
      state.pending = false;
      return Promise.resolve();
    }
    state.running = true;
    const done = this.flushTrackLike(state);
    state.done = done;
    return done;
  }

  /// Send the latest requested like state. Rapid clicks coalesce when
  /// the final state matches the request in flight.
  private async flushTrackLike(state: TrackLikeState): Promise<void> {
    try {
      while (state.pending) {
        state.pending = false;
        if (state.desired === state.confirmed) continue;
        const requested = state.desired;
        try {
          await this.api.setTrackLike(state.provider, state.trackId, requested);
          state.confirmed = requested;
          if (state.desired === requested) {
            this.notify(
              'success',
              requested
                ? `Added “${state.title}” to Liked Music.`
                : `Removed “${state.title}” from Liked Music.`,
            );
            state.pending = false;
            break;
          }
        } catch (error) {
          if (state.desired !== requested) continue;
          this.applyTrackLike(state.provider, state.trackId, state.confirmed);
          this.report(error);
          state.pending = false;
          break;
        }
      }
    } finally {
      state.running = false;
      state.done = undefined;
      if (!state.pending) {
        this.trackLikes.delete(`${state.provider}:${state.trackId}`);
      }
    }
  }

  /// Apply a like state to every local copy of one track.
  private applyTrackLike(
    provider: ProviderId,
    trackId: string,
    liked: boolean | null | undefined,
  ): void {
    const key = `${provider}:${trackId}`;
    const apply = (entry: Track): Track =>
      `${entry.provider}:${entry.track_id}` === key ? { ...entry, liked } : entry;
    if (this.playlist) {
      this.playlist = { ...this.playlist, tracks: this.playlist.tracks.map(apply) };
    }
    if (this.queue) {
      this.queue = {
        ...this.queue,
        items: this.queue.items.map((item) => ({ ...item, track: apply(item.track) })),
      };
    }
    if (this.searchResults) {
      this.searchResults = {
        ...this.searchResults,
        tracks: this.searchResults.tracks.map(apply),
      };
    }
    if (this.trackDetail) {
      this.trackDetail = { ...this.trackDetail, track: apply(this.trackDetail.track) };
    }
  }

  /// Retry the selected download. Queue-only, like the TUI: the retry
  /// button only exists on queue items, and a selected library or
  /// playlist track may not be in the queue at all.
  async retrySelected(): Promise<void> {
    if (this.view.kind !== 'queue') return;
    const track = this.queue?.items[this.selection]?.track;
    if (track) await this.retryDownload(track);
  }

  openCreatePlaylist(): void {
    if (!this.canCreatePlaylist) return;
    // The create form lives in the library header.
    if (this.view.kind !== 'library') this.openLibrary();
    this.createPlaylistName = '';
    this.createPlaylistOpen = true;
  }

  closeCreatePlaylist(): void {
    this.createPlaylistOpen = false;
    this.createPlaylistName = '';
  }

  /// Open the rename form for the playlist the keyboard points at:
  /// the open playlist view, or the sidebar-selected playlist (which
  /// is opened first, since the form lives in the playlist header).
  openRenamePlaylist(): void {
    if (this.view.kind === 'local-playlist' && this.playlist) {
      this.renamePlaylistId = this.view.id;
      this.renamePlaylistName = this.playlist.playlist.name;
      this.renamePlaylistOpen = true;
      return;
    }
    if (this.focus === 'sidebar') {
      const entry = this.selectedSidebarEntry();
      if (entry?.kind === 'local') {
        void this.openLocalPlaylist(entry.playlist.id, entry.playlist.name).then(() => {
          this.renamePlaylistId = entry.playlist.id;
          this.renamePlaylistName = entry.playlist.name;
          this.renamePlaylistOpen = true;
        });
        return;
      }
    }
    if (!this.canEditPlaylist) return;
    const target =
      this.view.kind === 'playlist' && this.playlist
        ? {
            id: this.view.id,
            name: this.playlist.playlist.name,
            provider: this.view.provider,
          }
        : this.sidebarSelectedPlaylist
          ? {
              id: this.sidebarSelectedPlaylist.id,
              name: this.sidebarSelectedPlaylist.name,
              provider: this.playlistsProvider,
            }
          : null;
    if (!target) return;
    if (this.view.kind !== 'playlist' || this.view.id !== target.id) {
      void this.openPlaylist(target.id, target.name, target.provider);
    }
    this.renamePlaylistId = target.id;
    this.renamePlaylistName = target.name;
    this.renamePlaylistOpen = true;
  }

  closeRenamePlaylist(): void {
    this.renamePlaylistOpen = false;
    this.renamePlaylistId = null;
    this.renamePlaylistName = '';
  }

  get pickerPlaylists(): Array<{ kind: 'local' | 'provider'; playlist: Playlist }> {
    return [
      ...this.playlists.map((playlist) => ({
        kind: 'provider' as const,
        playlist,
      })),
      ...this.localPlaylists.map((playlist) => ({
        kind: 'local' as const,
        playlist,
      })),
    ];
  }

  /// Open the playlist picker for the selected track, the web
  /// equivalent of the TUI PickPlaylist overlay. No-ops with no
  /// selected track (e.g. the library view) or with no playlists.
  openPlaylistPicker(): void {
    if (this.focus === 'sidebar') return;
    const track = this.selectedTrack;
    if (!track) return;
    if (this.pickerPlaylists.length === 0) {
      this.notify('info', 'No playlists yet.');
      return;
    }
    this.pickerTrack = track;
    this.pickerSelection = 0;
    this.pickerOpen = true;
  }

  closePlaylistPicker(): void {
    this.pickerOpen = false;
    this.pickerTrack = null;
    this.pickerSelection = 0;
  }

  selectPicker(index: number): void {
    const count = this.pickerPlaylists.length;
    if (count === 0) {
      this.pickerSelection = 0;
      return;
    }
    this.pickerSelection = Math.max(0, Math.min(index, count - 1));
  }

  async confirmPicker(): Promise<boolean> {
    const track = this.pickerTrack;
    const entry = this.pickerPlaylists[this.pickerSelection];
    if (!track || !entry) return false;
    this.closePlaylistPicker();
    if (entry.kind === 'local') {
      return this.addLocalPlaylistTrack(entry.playlist.id, track);
    }
    return this.addPlaylistTracks(entry.playlist.id, track.provider, [track.track_id]);
  }

  openSearch(): void {
    this.searchMode = 'normal';
    this.searchPlaylistId = null;
    this.searchLocalPlaylistId = null;
    this.searchOpen = true;
  }

  openSearchForPlaylist(playlistId: string): void {
    this.clearSearchTimer();
    this.searchMode = 'add-to-playlist';
    this.searchPlaylistId = playlistId;
    this.searchLocalPlaylistId = null;
    this.searchQuery = '';
    this.searchResults = null;
    this.searchLoading = false;
    this.searchOpen = true;
  }

  openSearchForLocalPlaylist(playlistId: string): void {
    this.clearSearchTimer();
    this.searchMode = 'add-to-playlist';
    this.searchPlaylistId = null;
    this.searchLocalPlaylistId = playlistId;
    this.searchQuery = '';
    this.searchResults = null;
    this.searchLoading = false;
    this.searchOpen = true;
  }

  closeSearch(): void {
    this.searchOpen = false;
    this.searchMode = 'normal';
    this.searchPlaylistId = null;
    this.searchLocalPlaylistId = null;
  }

  async addSearchSelection(track: Track): Promise<void> {
    if (this.searchMode === 'add-to-playlist' && this.searchLocalPlaylistId) {
      await this.addLocalPlaylistTrack(this.searchLocalPlaylistId, track);
      return;
    }
    if (this.searchMode === 'add-to-playlist' && this.searchPlaylistId) {
      await this.addPlaylistTracks(this.searchPlaylistId, track.provider, [track.track_id]);
      return;
    }
    this.closeSearch();
    await this.playTrack(track);
  }

  setSearchQuery(query: string): void {
    this.searchQuery = query;
    this.clearSearchTimer();
    if (!query.trim()) {
      this.searchResults = null;
      this.searchLoading = false;
      return;
    }
    const timeout = this.options.setTimeoutFn ?? setTimeout;
    this.searchTimer = timeout(() => {
      void this.searchNow();
    }, this.options.searchDebounceMs);
  }

  async searchNow(): Promise<void> {
    const query = this.searchQuery.trim();
    if (!query) return;
    this.searchLoading = true;
    try {
      const results = await this.api.search(query, this.activeProvider);
      if (this.searchQuery.trim() === query) this.searchResults = results;
    } catch (error) {
      this.searchResults = null;
      this.report(error);
    } finally {
      this.searchLoading = false;
    }
  }

  toggleHelp(): void {
    this.helpOpen = !this.helpOpen;
  }

  openFullPlayer(): void {
    this.fullPlayerOpen = true;
    void this.loadTrackDetail();
  }

  /// Load the full detail for one track. Only Podverse serves a full
  /// description today; other providers return the empty state without
  /// a request.
  async loadTrackDetail(track: Track | null = this.currentTrack): Promise<void> {
    if (!track) {
      this.trackDetail = null;
      this.trackDetailKey = null;
      this.trackDetailLoading = false;
      return;
    }
    const key = `${track.provider}:${track.track_id}`;
    if (this.trackDetailKey === key) return;
    this.trackDetailKey = key;
    this.trackDetail = null;
    if (track.provider !== 'podverse') {
      this.trackDetailLoading = false;
      return;
    }
    const request = ++this.trackDetailRequest;
    this.trackDetailLoading = true;
    try {
      const detail = await this.api.trackDetail(track.provider, track.track_id);
      if (request === this.trackDetailRequest && this.trackDetailKey === key) {
        this.trackDetail = detail;
      }
    } catch (error) {
      if (request === this.trackDetailRequest) {
        this.trackDetail = null;
        if (error instanceof ApiError && error.code === 'not_found') {
          // The provider has no detail route for this track.
        } else {
          this.report(error);
        }
      }
    } finally {
      if (request === this.trackDetailRequest) {
        this.trackDetailLoading = false;
      }
    }
  }

  closeFullPlayer(): void {
    this.fullPlayerOpen = false;
  }

  toggleFullPlayer(): void {
    this.fullPlayerOpen = !this.fullPlayerOpen;
  }

  async openGeekStats(track: Track): Promise<void> {
    this.geekStatsOpen = true;
    this.geekStatsLoading = true;
    this.geekStats = null;
    this.geekStatsTrack = track;
    try {
      this.geekStats = await this.api.trackStats(track.provider, track.track_id);
    } catch (error) {
      this.report(error);
      this.geekStatsOpen = false;
    } finally {
      this.geekStatsLoading = false;
    }
  }

  closeGeekStats(): void {
    this.geekStatsOpen = false;
    this.geekStatsLoading = false;
    this.geekStats = null;
    this.geekStatsTrack = null;
  }

  toggleVisualizer(): void {
    this.visualizerOn = !this.visualizerOn;
    try {
      globalThis.localStorage?.setItem(VISUALIZER_KEY, this.visualizerOn ? 'on' : 'off');
    } catch {
      // Storage can be denied.
    }
  }
  setPlayerLayout(layout: PlayerLayout): void {
    this.playerLayout = layout;
    try {
      globalThis.localStorage?.setItem(PLAYER_LAYOUT_KEY, layout);
    } catch {
      // Ignore storage failures.
    }
  }

  togglePlayerLayout(): void {
    this.setPlayerLayout(this.playerLayout === 'compact' ? 'terminal' : 'compact');
  }

  closeOverlays(): void {
    if (this.videoOpen) {
      this.closeVideo();
      return;
    }
    if (this.fullPlayerOpen) {
      this.fullPlayerOpen = false;
      return;
    }
    if (this.searchOpen) {
      this.searchOpen = false;
      return;
    }
    if (this.helpOpen) {
      this.helpOpen = false;
      return;
    }
    if (this.pickerOpen) {
      this.closePlaylistPicker();
      return;
    }
    if (this.createPlaylistOpen) {
      this.closeCreatePlaylist();
      return;
    }
    if (this.createLocalPlaylistOpen) {
      this.closeCreateLocalPlaylist();
      return;
    }
    if (this.renamePlaylistOpen) {
      this.closeRenamePlaylist();
      return;
    }
    if (this.confirmClearQueue) {
      this.confirmClearQueue = false;
      return;
    }
    // Nothing open: Esc returns keyboard focus to the main view,
    // like the TUI.
    if (this.focus === 'sidebar') this.focus = 'main';
  }

  retryConnection(): void {
    this.events.retry();
  }

  handleEvent(event: EventKind): void {
    switch (event.type) {
      case 'snapshot':
        this.status = event.status;
        this.playbackUpdatedAt = Date.now();
        this.queue = event.queue;
        this.volume = event.status.playback.volume;
        this.notePlaybackEvent();
        this.syncVideoWithPlayback();
        break;
      case 'playback':
        this.patchPlayback(event.playback);
        this.notePlaybackEvent();
        break;
      case 'queue':
        this.queue = event.queue;
        if (this.status) {
          this.status = { ...this.status, queue_length: event.queue.items.length };
        }
        break;
      case 'download': {
        const changed =
          this.queue?.items.some(
            (item) =>
              item.track.provider === event.provider &&
              item.track.track_id === event.track_id &&
              !downloadStatusEqual(item.download, event.status),
          ) ?? false;
        if (changed && this.queue) {
          this.queue = {
            ...this.queue,
            items: this.queue.items.map((item) =>
              item.track.provider === event.provider && item.track.track_id === event.track_id
                ? { ...item, download: event.status }
                : item,
            ),
          };
          this.scheduleStatusRefresh();
        }
        break;
      }
      case 'offline':
        if (this.status) {
          this.status = { ...this.status, offline: event.enabled };
        }
        void this.loadPlaylists();
        if (this.view.kind === 'local-playlist') {
          void this.loadLocalPlaylist(this.view.id);
        }
        break;
      case 'track_ended':
        this.scheduleStatusRefresh();
        break;
      case 'error':
        this.notify('error', event.error.message);
        break;
      case 'library_changed':
        void this.loadPlaylists();
        void this.loadLocalPlaylists();
        if (this.view.kind === 'local-playlist') {
          void this.loadLocalPlaylist(this.view.id);
        }
        break;
    }
  }

  notify(
    severity: ToastSeverity,
    message: string,
    action?: Toast['action'],
  ): void {
    const toast: Toast = { id: ++this.toastSeq, severity, message, action };
    this.toasts = [...this.toasts, toast];
    const timeout = this.options.setTimeoutFn ?? setTimeout;
    const ttl = severity === 'error' ? this.options.toastTtlMs * 2 : this.options.toastTtlMs;
    const id = timeout(() => {
      this.liveToasts.delete(id);
      this.dismissToast(toast.id);
    }, ttl);
    this.liveToasts.add(id);
  }

  dismissToast(id: number): void {
    this.toasts = this.toasts.filter((toast) => toast.id !== id);
  }

  downloadStatusFor(track: Track): DownloadStatus {
    return (
      this.queue?.items.find(
        (item) => item.track.provider === track.provider && item.track.track_id === track.track_id,
      )?.download ?? {
        state: 'not_downloaded',
      }
    );
  }

  /// Mark the playback state as newer. An in-flight status refresh
  /// must not overwrite state that arrived after the request started.
  private bumpStatusGeneration(): void {
    this.statusGeneration += 1;
  }

  private applyStatus(status: Status): void {
    this.status = status;
    this.playbackUpdatedAt = Date.now();
    this.volume = status.playback.volume;
    this.bumpStatusGeneration();
    this.updatePlaybackWatch();
    this.syncVideoWithPlayback();
  }

  private patchPlayback(patch: Partial<Status['playback']>): void {
    if (!this.status) return;
    this.status = {
      ...this.status,
      playback: { ...this.status.playback, ...patch },
    };
    this.playbackUpdatedAt = Date.now();
    if (patch.volume !== undefined) this.volume = patch.volume;
    this.bumpStatusGeneration();
    this.updatePlaybackWatch();
    this.syncVideoWithPlayback();
  }

  private syncVideoWithPlayback(): void {
    if (!this.videoOpen) return;
    const track = this.currentTrack;
    if (!track) {
      this.hideVideo();
      return;
    }
    if (
      !this.videoTrack ||
      track.provider !== this.videoTrack.provider ||
      track.track_id !== this.videoTrack.track_id
    ) {
      this.hideVideo();
      return;
    }
    if (this.videoPreparing || this.videoSwitching || this.videoReturning) return;
    if (this.videoFormat && this.videoTrack) {
      this.videoTrack = track;
    }
  }

  private report(error: unknown): void {
    if (error instanceof ApiError && error.code === 'network_error') {
      this.connection = 'offline';
    }
    this.handleAuthError(error);
    // Keep the auth banner as the only message for an expired
    // session. Every load path reports through this method, so the
    // rule covers search and queue loads as well as library loads.
    if (error instanceof ApiError && error.code === 'auth_expired') return;
    this.notify('error', describeError(error, this.activeProviderName));
  }

  private handleAuthError(error: unknown): void {
    if (error instanceof ApiError && error.code === 'auth_expired') {
      // The daemon sets the provider state before it returns 401.
      // Re-read it so the banner shows the source and message.
      void this.loadProviders();
      void this.refreshStatus();
    }
  }

  /// Keep the auth banner as the only message for an expired session.
  private setLoadError(
    error: unknown,
    provider: ProviderId = this.activeProvider,
  ): void {
    if (error instanceof ApiError && error.code === 'auth_expired') return;
    this.error = describeError(error, this.providerLabel(provider));
  }

  private scheduleStatusRefresh(): void {
    this.clearStatusRefreshTimer();
    const timeout = this.options.setTimeoutFn ?? setTimeout;
    this.statusRefreshTimer = timeout(() => {
      this.statusRefreshTimer = null;
      void this.refreshStatus();
    }, 300);
  }

  /// Record a playback event from the stream. Only stream events move
  /// this clock: a REST status refresh must not hide a dead stream.
  /// The daemon publishes a playback event every 500 ms while it plays,
  /// so 2 s without one means the stream stopped. A real event also
  /// proves the stream is healthy, so it resets the retry backoff.
  private notePlaybackEvent(): void {
    this.lastPlaybackEventMs = Date.now();
    this.playbackStaleRefreshed = false;
    this.playbackStaleRetried = false;
    this.playbackStaleRetryCount = 0;
    this.bumpStatusGeneration();
    this.updatePlaybackWatch();
  }

  /// Start a new watch period after a reconnect. The old silence no
  /// longer counts against the new connection. A reconnect alone does
  /// not reset the retry backoff: only a playback event proves the
  /// new stream publishes, so a silent rebuild keeps the longer wait.
  private resetPlaybackWatch(): void {
    this.lastPlaybackEventMs = Date.now();
    this.playbackStaleRefreshed = false;
    this.playbackStaleRetried = false;
    this.updatePlaybackWatch();
  }

  /// Run the watchdog only while playback runs. Pause, stop, and
  /// dispose clear it. A fresh episode starts with the first retry
  /// threshold, so a pause also resets the retry backoff.
  private updatePlaybackWatch(): void {
    if (this.status?.playback.state !== 'playing') {
      this.clearPlaybackWatchTimer();
      this.lastPlaybackEventMs = null;
      this.playbackStaleRefreshed = false;
      this.playbackStaleRetried = false;
      this.playbackStaleRetryCount = 0;
      return;
    }
    if (this.lastPlaybackEventMs === null) this.lastPlaybackEventMs = Date.now();
    this.startPlaybackWatchTimer();
  }

  private startPlaybackWatchTimer(): void {
    if (this.playbackWatchTimer !== null) return;
    // Browser timer functions require the global receiver when called
    // through the options object.
    const interval = this.options.setIntervalFn ?? setInterval.bind(globalThis);
    this.playbackWatchTimer = interval(
      () => this.checkPlaybackStaleness(),
      PLAYBACK_WATCH_INTERVAL_MS,
    );
  }

  private clearPlaybackWatchTimer(): void {
    if (this.playbackWatchTimer !== null) {
      const clear = this.options.clearIntervalFn ?? clearInterval.bind(globalThis);
      clear(this.playbackWatchTimer);
      this.playbackWatchTimer = null;
    }
  }

  /// Silence before the next stream rebuild. The threshold doubles
  /// after each rebuild that brings no playback event, up to the cap.
  /// A silent stream is rebuilt less often instead of every 5 s.
  private playbackStaleRetryMs(): number {
    return Math.min(
      PLAYBACK_STALE_RETRY_BASE_MS * 2 ** this.playbackStaleRetryCount,
      PLAYBACK_STALE_RETRY_MAX_MS,
    );
  }

  /// Check a playing track for stalled playback events. At 2 s without
  /// an event, re-read the status: the daemon computes the live position
  /// from the audio clock, so the bar advances again. At 5 s without
  /// an event, rebuild the stream for the first time. Later rebuilds
  /// wait longer: the threshold doubles after each silent rebuild, up
  /// to 60 s. A playback event resets the threshold to 5 s. Each step
  /// runs once per watch period, until a new event or a reconnect
  /// starts a new period.
  private checkPlaybackStaleness(): void {
    const playback = this.status?.playback;
    if (!playback || playback.state !== 'playing' || this.lastPlaybackEventMs === null) {
      this.clearPlaybackWatchTimer();
      return;
    }
    const silentMs = Date.now() - this.lastPlaybackEventMs;
    if (silentMs >= this.playbackStaleRetryMs() && !this.playbackStaleRetried) {
      this.playbackStaleRetried = true;
      this.playbackStaleRetryCount = Math.min(
        this.playbackStaleRetryCount + 1,
        PLAYBACK_STALE_RETRY_MAX_COUNT,
      );
      this.events.retry();
      return;
    }
    if (silentMs >= PLAYBACK_STALE_REFRESH_MS && !this.playbackStaleRefreshed) {
      this.playbackStaleRefreshed = true;
      void this.refreshStatus();
    }
  }

  private clearStatusRefreshTimer(): void {
    if (this.statusRefreshTimer !== null) {
      const clear = this.options.clearTimeoutFn ?? clearTimeout;
      clear(this.statusRefreshTimer);
      this.statusRefreshTimer = null;
    }
  }

  private clearSearchTimer(): void {
    if (this.searchTimer !== null) {
      const clear = this.options.clearTimeoutFn ?? clearTimeout;
      clear(this.searchTimer);
      this.searchTimer = null;
    }
  }

  private parseLocation(): void {
    const hash = window.location.hash;
    if (hash.startsWith('#/queue')) {
      this.view = { kind: 'queue' };
    } else if (hash.startsWith('#/history')) {
      this.view = { kind: 'history' };
    } else if (hash.startsWith('#/local-playlist/')) {
      const id = decodeURIComponent(hash.slice('#/local-playlist/'.length));
      this.view = id ? { kind: 'local-playlist', id } : { kind: 'library' };
    } else if (hash.startsWith('#/playlist/')) {
      const rest = hash.slice('#/playlist/'.length);
      const separator = rest.indexOf('/');
      if (separator === -1) {
        const id = decodeURIComponent(rest);
        if (id) {
          this.view = {
            kind: 'playlist',
            provider: resolvePlaylistProvider(this.activeProvider, id),
            id,
          };
        }
      } else {
        const provider = decodeURIComponent(rest.slice(0, separator));
        const id = decodeURIComponent(rest.slice(separator + 1));
        if (isProviderId(provider) && id) {
          this.view = {
            kind: 'playlist',
            provider: resolvePlaylistProvider(provider, id),
            id,
          };
        } else {
          this.view = { kind: 'library' };
          this.notify('error', 'This playlist URL names an unknown provider.');
        }
      }
    } else {
      this.view = { kind: 'library' };
    }
  }

  private syncLocation(): void {
    const hash =
      this.view.kind === 'library'
        ? '#/library'
        : this.view.kind === 'queue'
          ? '#/queue'
          : this.view.kind === 'history'
            ? '#/history'
            : this.view.kind === 'local-playlist'
              ? `#/local-playlist/${encodeURIComponent(this.view.id)}`
              : playlistHash(this.view.provider, this.view.id);
    if (window.location.hash !== hash) {
      window.history.replaceState(null, '', hash);
    }
  }
}
