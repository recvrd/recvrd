import { fireEvent, render, screen } from '@testing-library/svelte';
import { tick } from 'svelte';
import { describe, expect, it } from 'vitest';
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

    await fireEvent.error(video!);
    expect(screen.getByRole('alert')).toHaveTextContent('The video could not play.');

    await fireEvent.click(screen.getByRole('button', { name: 'Close video player' }));
    await tick();
    expect(screen.queryByRole('dialog', { name: 'Video player' })).not.toBeInTheDocument();
  });
});
