import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { describe, expect, it } from 'vitest';
import NowPlaying from './NowPlaying.svelte';
import { AppStore } from '../store.svelte';
import { downloadStatus, makeApi, makeQueue, makeStatus, makeTrack } from '../../test/fixtures';
import type { PlaybackSnapshot } from '@api/PlaybackSnapshot';

function makeStore(playback: Partial<PlaybackSnapshot> = {}) {
  const api = makeApi();
  const store = new AppStore(api);
  const track = makeTrack('v1');
  store.status = makeStatus({
    playback: {
      state: 'playing',
      current: track,
      position_secs: 30,
      volume: 50,
      repeat: 'off',
      shuffle: false,
      ...playback,
    },
  });
  store.queue = makeQueue([track]);
  return { api, store, track };
}

describe('NowPlaying', () => {
  it('renders the current track and controls playback', async () => {
    const { api, store } = makeStore();
    render(NowPlaying, { props: { store } });

    expect(screen.getByText('Track v1')).toBeInTheDocument();
    expect(screen.getByText(/Artist/)).toBeInTheDocument();

    await fireEvent.click(screen.getByRole('button', { name: 'Pause' }));
    expect(api.pause).toHaveBeenCalledOnce();
    await tick();
    expect(store.status?.playback.state).toBe('paused');

    await fireEvent.click(screen.getByRole('button', { name: 'Next track' }));
    expect(api.next).toHaveBeenCalledOnce();
  });

  it('shows cover art for the current track', () => {
    const { store } = makeStore();
    const { container } = render(NowPlaying, { props: { store } });

    const cover = container.querySelector<HTMLImageElement>('.track .cover');
    expect(cover?.getAttribute('src')).toBe('/api/tracks/youtube/v1/cover');
  });

  it('shows provider metadata and the stream source', () => {
    const api = makeApi();
    const store = new AppStore(api);
    const track = makeTrack('v1', {
      provider: 'podverse',
      metadata: {
        channel_title: 'Rock The Halls',
        season_number: 1,
        episode_number: 2,
        year: 2026,
      },
    });
    store.status = makeStatus({
      playback: {
        state: 'playing',
        current: track,
        position_secs: 10,
        volume: 50,
        repeat: 'off',
        shuffle: false,
        source_kind: 'stream',
      },
    });
    store.queue = makeQueue([track], {
      items: [{ track, download: { state: 'downloading', progress: 40 } }],
    });
    render(NowPlaying, { props: { store } });

    expect(screen.getByText('Rock The Halls · S1E2 · 2026')).toBeInTheDocument();
    expect(screen.getByText('streaming')).toBeInTheDocument();
    expect(screen.getByText('40%')).toBeInTheDocument();
  });

  it('shows one cached badge for a downloaded track that plays from a file', async () => {
    const api = makeApi();
    const store = new AppStore(api);
    const track = makeTrack('v1');
    store.status = makeStatus({
      playback: {
        state: 'playing',
        current: track,
        position_secs: 10,
        volume: 50,
        repeat: 'off',
        shuffle: false,
        source_kind: 'file',
      },
    });
    store.queue = makeQueue([track], {
      items: [{ track, download: downloadStatus('downloaded') }],
    });
    render(NowPlaying, { props: { store } });

    expect(screen.getAllByText('cached')).toHaveLength(1);
  });

  it('shows both badges for a downloaded track that streams', async () => {
    const api = makeApi();
    const store = new AppStore(api);
    const track = makeTrack('v1');
    store.status = makeStatus({
      playback: {
        state: 'playing',
        current: track,
        position_secs: 10,
        volume: 50,
        repeat: 'off',
        shuffle: false,
        source_kind: 'stream',
      },
    });
    store.queue = makeQueue([track], {
      items: [{ track, download: downloadStatus('downloaded') }],
    });
    render(NowPlaying, { props: { store } });

    expect(screen.getByText('streaming')).toBeInTheDocument();
    expect(screen.getByText('cached')).toBeInTheDocument();
  });

  it('opens the full player', async () => {
    const { store } = makeStore();
    render(NowPlaying, { props: { store } });

    await fireEvent.click(screen.getByRole('button', { name: 'Open full player' }));
    expect(store.fullPlayerOpen).toBe(true);
  });

  it('seeks and changes the volume', async () => {
    const { api, store } = makeStore();
    render(NowPlaying, { props: { store } });

    const seek = screen.getByLabelText('Seek');
    await fireEvent.input(seek, { target: { value: '60' } });
    expect(seek).toHaveValue('60');
    expect(api.seek).not.toHaveBeenCalled();
    await fireEvent.change(seek, { target: { value: '60' } });
    expect(api.seek).toHaveBeenCalledWith(60);

    const volume = screen.getByLabelText('Volume');
    await fireEvent.input(volume, { target: { value: '70' } });
    expect(api.setVolume).not.toHaveBeenCalled();
    await fireEvent.change(volume, { target: { value: '70' } });
    expect(api.setVolume).toHaveBeenCalledWith(70);
  });

  it('offers a retry for failed downloads', async () => {
    const { api, store, track } = makeStore();
    store.queue = makeQueue([track], {
      items: [{ track, download: downloadStatus('failed') }],
    });
    render(NowPlaying, { props: { store } });

    const retry = screen.getByRole('button', { name: /Download failed/ });
    await fireEvent.click(retry);
    expect(api.retryDownload).toHaveBeenCalledWith(expect.objectContaining({ track_id: 'v1' }));
  });

  it('handles the empty state', () => {
    const store = new AppStore(makeApi());
    store.status = makeStatus();
    render(NowPlaying, { props: { store } });
    expect(screen.getByText('Nothing playing')).toBeInTheDocument();
    expect(screen.getByLabelText('Seek')).toBeDisabled();
  });

  it('shows shuffle and repeat state', async () => {
    const { api, store } = makeStore({ shuffle: true, repeat: 'all' });
    render(NowPlaying, { props: { store } });

    expect(screen.getByRole('button', { name: 'Shuffle' })).toHaveAttribute(
      'aria-pressed',
      'true',
    );
    await fireEvent.click(screen.getByRole('button', { name: /Repeat mode/ }));
    expect(api.setRepeat).toHaveBeenCalledWith('one');
  });

  it('switches between compact and terminal player layouts', async () => {
    const { api, store } = makeStore();
    const { container } = render(NowPlaying, { props: { store } });

    const footer = container.querySelector('.now-playing');
    expect(footer).toHaveClass('compact');
    expect(screen.getByRole('button', { name: 'Switch player layout' })).toHaveTextContent(
      'terminal',
    );

    await fireEvent.click(screen.getByRole('button', { name: 'Switch player layout' }));
    await tick();

    expect(store.playerLayout).toBe('terminal');
    expect(footer).toHaveClass('terminal');
    expect(screen.getByText('Track 1 of 1')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Pause' })).toHaveTextContent('pause');

    await fireEvent.click(screen.getByRole('button', { name: 'Pause' }));
    expect(api.pause).toHaveBeenCalledOnce();
  });
});
