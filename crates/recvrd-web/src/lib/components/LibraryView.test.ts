import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { describe, expect, it, vi } from 'vitest';
import LibraryView from './LibraryView.svelte';
import { AppStore } from '../store.svelte';
import {
  makeApi,
  makeFormattedTrack,
  makeLocalPlaylist,
  makePlaylist,
  makePlaylistDetail,
  makeProviderInfo,
  makeRssFeed,
  makeStatus,
  makeTrack,
} from '../../test/fixtures';

function setupLibrary() {
  const api = makeApi();
  const store = new AppStore(api);
  store.view = { kind: 'library' };
  store.playlists = [makePlaylist('p1')];
  return { api, store };
}

function setupRssLibrary() {
  const api = makeApi();
  const store = new AppStore(api);
  // Keep one feed card across reloads: the mock playlist list
  // ignores the provider, so scope it to the feed here.
  api.playlists = vi.fn(async () => [
    makePlaylist('0123456789abcdef', { name: 'Test Tones' }),
  ]);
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
        covers: true,
      },
      auth: { state: 'ok', source: null, message: null },
    }),
  ];
  store.activeProvider = 'rss';
  store.view = { kind: 'library' };
  store.playlists = [makePlaylist('0123456789abcdef', { name: 'Test Tones' })];
  store.rssFeeds = [makeRssFeed()];
  return { api, store };
}

function setupPlaylist() {
  const api = makeApi();
  const store = new AppStore(api);
  const playlist = makePlaylist('p1');
  store.view = { kind: 'playlist', provider: 'youtube', id: 'p1', name: playlist.name };
  store.playlist = makePlaylistDetail(playlist, [makeTrack('v1'), makeTrack('v2')]);
  store.playlists = [playlist];
  return { api, store };
}

function setupLocalPlaylist(tracks = [makeTrack('v1'), makeTrack('v2')]) {
  const api = makeApi();
  const store = new AppStore(api);
  const playlist = makeLocalPlaylist('lp1', { name: 'Mix', item_count: tracks.length });
  store.view = { kind: 'local-playlist', id: 'lp1', name: 'Mix' };
  store.playlist = makePlaylistDetail(playlist, tracks);
  store.localPlaylists = [playlist];
  store.providers = [makeProviderInfo()];
  return { api, store };
}

describe('LibraryView', () => {
  it('shows the current track art on the dashboard and opens the full player', async () => {
    const { store } = setupLibrary();
    const track = makeTrack('v9', {
      title: 'Dashboard Song',
      artist: 'Dashboard Artist',
      album: 'Dashboard Album',
    });
    store.status = makeStatus({
      playback: {
        state: 'playing',
        current: track,
        position_secs: 30,
        volume: 50,
        repeat: 'off',
        shuffle: false,
      },
    });
    const { container } = render(LibraryView, { props: { store } });

    expect(
      screen.getByRole('heading', { level: 2, name: 'Dashboard Song' }),
    ).toBeInTheDocument();
    expect(container.querySelector<HTMLImageElement>('.np-art img')?.getAttribute('src')).toBe(
      '/api/tracks/youtube/v9/cover',
    );

    await fireEvent.click(screen.getByRole('button', { name: 'Full player' }));
    expect(store.fullPlayerOpen).toBe(true);
  });

  it('creates a playlist from the library', async () => {
    const { api, store } = setupLibrary();
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'New playlist' }));
    await fireEvent.input(screen.getByLabelText('New playlist name'), {
      target: { value: 'Mix' },
    });
    await fireEvent.submit(container.querySelector('form')!);

    expect(api.createPlaylist).toHaveBeenCalledWith({
      title: 'Mix',
      description: '',
      privacy: 'private',
    });
    expect(api.playlists).toHaveBeenCalled();
  });

  it('adds a feed from the RSS library', async () => {
    const { api, store } = setupRssLibrary();
    const { container } = render(LibraryView, { props: { store } });

    expect(screen.getByRole('button', { name: 'Add feed' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Refresh feeds' })).toBeInTheDocument();

    await fireEvent.click(screen.getByRole('button', { name: 'Add feed' }));
    await fireEvent.input(screen.getByLabelText('Feed URL'), {
      target: { value: 'https://example.com/other.xml' },
    });
    await fireEvent.submit(container.querySelector('form')!);

    expect(api.addRssFeed).toHaveBeenCalledWith('https://example.com/other.xml');
  });

  it('refreshes and removes a feed from its card', async () => {
    const { api, store } = setupRssLibrary();
    render(LibraryView, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    expect(api.refreshRssFeed).toHaveBeenCalledWith('0123456789abcdef');

    await fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Remove?' }));
    expect(api.removeRssFeed).toHaveBeenCalledWith('0123456789abcdef');
  });

  it('renames and deletes a playlist with confirmation', async () => {
    const { api, store } = setupPlaylist();
    render(LibraryView, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'Rename' }));
    const input = screen.getByLabelText('Playlist name');
    await fireEvent.input(input, { target: { value: 'New name' } });
    await fireEvent.submit(input.closest('form')!);
    await tick();

    expect(api.updatePlaylist).toHaveBeenCalledWith('p1', { title: 'New name' });
    expect(store.playlist?.playlist.name).toBe('New name');

    await fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    expect(screen.getByText(/Delete “New name”\?/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    expect(api.deletePlaylist).toHaveBeenCalledWith('p1');
  });

  it('shows the library name when the daemon returns the raw playlist ID', () => {
    const { store } = setupPlaylist();
    const id = 'VLPLEuTNuVCEhNwBcYRtEfw52PMGYPpyX1v4';
    store.view = { kind: 'playlist', provider: 'youtube', id, name: 'Christmas Classics' };
    store.playlist = makePlaylistDetail(makePlaylist(id, { name: id }), [
      makeTrack('v1'),
    ]);
    render(LibraryView, { props: { store } });

    expect(
      screen.getByRole('heading', { level: 1, name: 'Christmas Classics' }),
    ).toBeInTheDocument();
    expect(screen.queryByText(id)).not.toBeInTheDocument();
  });

  it('plays the open playlist with its provider', async () => {
    const { api, store } = setupPlaylist();
    store.view = {
      kind: 'playlist',
      provider: 'rss',
      id: 'p1',
      name: 'Playlist p1',
    };
    render(LibraryView, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'Play all' }));
    await tick();

    expect(api.playPlaylist).toHaveBeenCalledWith('p1', 'rss');
  });

  it('opens the matching RSS feed from playlist detail', async () => {
    const { api, store } = setupPlaylist();
    store.view = {
      kind: 'playlist',
      provider: 'podverse',
      id: 'channel',
      name: 'Podverse Feed',
    };
    const playlist = makePlaylist('channel', {
      name: 'Podverse Feed',
      links: [{ provider: 'rss', id: 'feed1', name: 'RSS Feed' }],
    });
    store.playlist = makePlaylistDetail(playlist, [makeTrack('v1')]);
    render(LibraryView, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'Also in RSS' }));
    await tick();

    expect(api.playlist).toHaveBeenCalledWith('feed1', 'rss');
    expect(store.view).toEqual({
      kind: 'playlist',
      provider: 'rss',
      id: 'feed1',
      name: 'RSS Feed',
    });
  });

  it('likes a playlist track when the account is signed in', async () => {
    const { store } = setupPlaylist();
    store.providers = [makeProviderInfo()];
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Like' }));
    await tick();

    expect(store.playlist?.tracks[0].liked).toBe(true);
    expect(screen.getByLabelText('Liked')).toBeInTheDocument();
  });

  it('shows the liked marker before the daemon answers', async () => {
    const { api, store } = setupPlaylist();
    store.providers = [makeProviderInfo()];
    api.setTrackLike = vi.fn(() => new Promise<{ ok: boolean }>(() => {}));
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Like' }));
    await tick();

    expect(store.playlist?.tracks[0].liked).toBe(true);
    expect(screen.getByLabelText('Liked')).toBeInTheDocument();
  });

  it('hides the like action when the account is signed out', async () => {
    const { store } = setupPlaylist();
    store.providers = [
      makeProviderInfo({
        auth: { state: 'expired', source: null, message: null },
      }),
    ];
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    expect(screen.queryByRole('menuitem', { name: 'Like' })).not.toBeInTheDocument();
  });

  it('opens the search palette to add tracks', async () => {
    const { store } = setupPlaylist();
    render(LibraryView, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'Add tracks' }));
    expect(store.searchMode).toBe('add-to-playlist');
    expect(store.searchPlaylistId).toBe('p1');
    expect(store.searchOpen).toBe(true);
  });

  it('moves a playlist track down', async () => {
    const { api, store } = setupPlaylist();
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Move down' }));
    expect(api.movePlaylistTrack).toHaveBeenCalledWith('p1', 0, 1);
  });

  it('removes a playlist track after confirmation', async () => {
    const { api, store } = setupPlaylist();
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Remove from playlist' }));
    expect(screen.getByText(/Remove “Track v1”/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
    await tick();

    expect(api.removePlaylistTracks).toHaveBeenCalledWith('p1', [0]);
    expect(store.playlist?.tracks).toHaveLength(1);
  });

  it('renders and acts on a local playlist', async () => {
    const { api, store } = setupLocalPlaylist();
    const { container } = render(LibraryView, { props: { store } });

    expect(screen.getByRole('heading', { level: 1, name: 'Mix' })).toBeInTheDocument();
    expect(container.querySelector('.eyebrow')?.textContent).toBe('Local playlist');
    const exportLink = screen.getByRole('link', { name: 'Export OPML' });
    expect(exportLink).toHaveAttribute('href', '/api/local-playlists/lp1/opml');
    expect(exportLink).toHaveAttribute('download');

    await fireEvent.click(screen.getByRole('button', { name: 'Play all' }));
    await tick();
    expect(api.playLocalPlaylist).toHaveBeenCalledWith('lp1');

    await fireEvent.click(screen.getByRole('button', { name: 'Add tracks' }));
    expect(store.searchLocalPlaylistId).toBe('lp1');
    expect(store.searchMode).toBe('add-to-playlist');

    await fireEvent.click(screen.getByRole('button', { name: 'Rename' }));
    const input = screen.getByLabelText('Playlist name');
    await fireEvent.input(input, { target: { value: 'Road trip' } });
    await fireEvent.submit(input.closest('form')!);
    await tick();
    expect(api.updateLocalPlaylist).toHaveBeenCalledWith('lp1', 'Road trip');
    expect(store.playlist?.playlist.name).toBe('Road trip');

    await fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    expect(screen.getByText(/Delete “Road trip”\?/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await tick();
    expect(api.deleteLocalPlaylist).toHaveBeenCalledWith('lp1');
  });

  it('moves a track in a local playlist', async () => {
    const { api, store } = setupLocalPlaylist();
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Move down' }));
    expect(api.reorderLocalPlaylistTrack).toHaveBeenCalledWith('lp1', 0, 1);
  });

  it('removes a track from a local playlist after confirmation', async () => {
    const { api, store } = setupLocalPlaylist();
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Remove from playlist' }));
    expect(screen.getByText(/Remove “Track v1”/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
    await tick();
    expect(api.removeLocalPlaylistTrack).toHaveBeenCalledWith('lp1', 0);
  });

  it('selects the default podcast format and plays a video format in the dialog', async () => {
    const api = makeApi();
    const store = new AppStore(api);
    const track = makeFormattedTrack('v1', { title: 'Episode 1' });
    const playlist = makePlaylist('feed1', { name: 'Video Show', subtitle: 'RSS' });
    store.view = { kind: 'playlist', provider: 'rss', id: 'feed1', name: 'Video Show' };
    store.playlist = makePlaylistDetail(playlist, [track]);
    store.playlists = [playlist];
    const { container } = render(LibraryView, { props: { store } });

    const select = screen.getByLabelText('Podcast format');
    expect(select).toHaveValue('audio');
    await fireEvent.change(select, { target: { value: 'video' } });
    expect(store.podcastFormat).toBe('video');

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    await fireEvent.click(
      screen.getByRole('menuitem', { name: 'Play Full HD Video' }),
    );
    await tick();
    expect(store.videoOpen).toBe(true);
    expect(store.videoPreparing).toBe(true);
    expect(store.videoUrl).toBe('/api/tracks/rss/v1/media?format=video-1080p');
    expect(api.playTrack).toHaveBeenCalledOnce();
    expect(vi.mocked(api.playTrack).mock.calls[0][0].source?.kind).toBe('audio');
    expect(api.pause).not.toHaveBeenCalled();
  });

  it('checks like capability per track in a local playlist', async () => {
    const youtube = makeTrack('v1');
    const rss = makeTrack('r1', { provider: 'rss' });
    const { store } = setupLocalPlaylist([youtube, rss]);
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
    const { container } = render(LibraryView, { props: { store } });

    await fireEvent.contextMenu(container.querySelectorAll('.row')[0]);
    expect(screen.getByRole('menuitem', { name: 'Like' })).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Like' }));
    await tick();
    expect(store.playlist?.tracks[0].liked).toBe(true);

    await fireEvent.contextMenu(container.querySelectorAll('.row')[1]);
    expect(screen.queryByRole('menuitem', { name: 'Like' })).not.toBeInTheDocument();
  });
});
