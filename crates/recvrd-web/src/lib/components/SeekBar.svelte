<script lang="ts">
  import { formatDuration } from '../api';

  let {
    position,
    duration,
    onseek,
    variant = 'compact',
  }: {
    position: number;
    duration: number;
    onseek: (seconds: number) => void;
    variant?: 'compact' | 'full';
  } = $props();

  let scrub = $state<number | null>(null);
  const shown = $derived(scrub ?? position);

  function commit(value: number): void {
    scrub = null;
    onseek(value);
  }
</script>

<div class="seek {variant}">
  <span class="time">{formatDuration(shown)}</span>
  <input
    type="range"
    min="0"
    max={Math.max(duration, 1)}
    step="1"
    value={shown}
    disabled={duration === 0}
    aria-label="Seek"
    aria-valuetext={`${formatDuration(shown)} of ${formatDuration(duration)}`}
    onpointerdown={(event) => {
      scrub = Number(event.currentTarget.value);
    }}
    oninput={(event) => {
      scrub = Number(event.currentTarget.value);
    }}
    onchange={(event) => commit(Number(event.currentTarget.value))}
  />
  <span class="time">{formatDuration(duration)}</span>
</div>

<style>
  .seek {
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }

  .seek input[type='range'] {
    flex: 1;
    height: 4px;
  }

  .time {
    font-size: 0.7rem;
    color: var(--fg-muted);
    font-variant-numeric: tabular-nums;
    min-width: 2.4rem;
    text-align: center;
  }

  .seek.full {
    gap: 0.8rem;
    width: 100%;
    max-width: 1200px;
    margin: 0 auto;
  }

  .seek.full input[type='range'] {
    height: 8px;
    cursor: pointer;
  }

  .seek.full .time {
    min-width: 3.6rem;
    font-size: 0.82rem;
  }

  @media (max-width: 800px) {
    .seek.full input[type='range'] {
      height: 6px;
    }
  }
</style>
