import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { describe, expect, it, vi } from 'vitest';
import VideoPlayer from './VideoPlayer.svelte';
import { AppStore } from '../store.svelte';
import { makeApi, makeFormattedTrack } from '../../test/fixtures';

describe('VideoPlayer', () => {
  it('plays the selected video format from the media route and closes', async () => {
    const store = new AppStore(makeApi());
    const track = makeFormattedTrack('v1', { title: 'Episode 1' });
    const format = track.formats?.find((entry) => entry.id === 'video-1080p');
    expect(format).toBeDefined();
    await store.openVideo(track, format!);
    render(VideoPlayer, { props: { store } });
    await tick();

    expect(screen.getByRole('dialog', { name: 'Video player' })).toBeInTheDocument();
    expect(screen.getByText('Episode 1')).toBeInTheDocument();
    expect(screen.getByText('Full HD Video')).toBeInTheDocument();
    const video = document.querySelector('video');
    expect(video?.getAttribute('src')).toBe('/api/tracks/rss/v1/media?format=video-1080p');
    expect(video?.controls).toBe(true);
    expect(video?.muted).toBe(false);

    await fireEvent.error(video!);
    expect(screen.getByRole('alert')).toHaveTextContent('The video could not play.');

    await fireEvent.click(screen.getByRole('button', { name: 'Close video player' }));
    await tick();
    expect(screen.queryByRole('dialog', { name: 'Video player' })).not.toBeInTheDocument();
  });

  it('starts at the saved position and reports native video state', async () => {
    const store = new AppStore(makeApi());
    const track = makeFormattedTrack('v1');
    const format = track.formats?.find((entry) => entry.id === 'video-1080p');
    await store.openVideo(track, format!, 42, true);
    render(VideoPlayer, { props: { store } });
    await tick();

    const video = document.querySelector('video')!;
    Object.defineProperty(video, 'readyState', { value: 1, configurable: true });
    Object.defineProperty(video, 'paused', {
      value: false,
      writable: true,
      configurable: true,
    });
    Object.defineProperty(video, 'ended', { value: false, configurable: true });
    Object.defineProperty(video, 'currentTime', {
      value: 0,
      writable: true,
      configurable: true,
    });
    const play = vi.fn(() => Promise.resolve());
    video.play = play as typeof video.play;

    await fireEvent(video, new Event('loadedmetadata'));
    await tick();
    expect(play).toHaveBeenCalled();
    expect(video.currentTime).toBe(42);

    video.currentTime = 55;
    await fireEvent(video, new Event('timeupdate'));
    expect(store.videoPositionSecs).toBe(55);
    expect(store.videoPlaying).toBe(true);

    video.currentTime = 58;
    Object.defineProperty(video, 'paused', { value: true, configurable: true });
    await fireEvent(video, new Event('pause'));
    expect(store.videoPlaying).toBe(false);
    expect(store.videoPositionSecs).toBe(58);
  });
});
