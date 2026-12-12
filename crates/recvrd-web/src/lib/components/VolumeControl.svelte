<script lang="ts">
  let {
    volume,
    oninput,
    onchange,
    variant = 'compact',
  }: {
    volume: number;
    oninput: (value: number) => void;
    onchange: (value: number) => void;
    variant?: 'compact' | 'full';
  } = $props();
</script>

<div class="volume-control {variant}">
  <span aria-hidden="true">🔊</span>
  <input
    type="range"
    min="0"
    max="100"
    step="1"
    value={volume}
    aria-label="Volume"
    oninput={(event) => oninput(Number(event.currentTarget.value))}
    onchange={(event) => onchange(Number(event.currentTarget.value))}
  />
  <span class="percent">{volume}%</span>
</div>

<style>
  .volume-control {
    display: flex;
    align-items: center;
    gap: 0.45rem;
  }

  .volume-control input[type='range'] {
    width: 6rem;
    height: 4px;
  }

  .percent {
    font-size: 0.72rem;
    color: var(--fg-muted);
    min-width: 2.4rem;
    text-align: right;
    font-variant-numeric: tabular-nums;
  }

  .volume-control.full {
    justify-content: center;
    gap: 0.7rem;
    padding-bottom: 0.2rem;
  }

  .volume-control.full input[type='range'] {
    width: min(22rem, 60vw);
    height: 6px;
  }

  .volume-control.full .percent {
    min-width: 3rem;
    text-align: right;
    font-size: 0.78rem;
  }
</style>
