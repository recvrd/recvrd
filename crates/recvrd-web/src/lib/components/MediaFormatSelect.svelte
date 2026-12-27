<script lang="ts">
  import type { Track } from '@api/Track';
  import type { AppStore } from '../store.svelte';

  let { store, track }: { store: AppStore; track: Track | null } = $props();
</script>

{#if track && (track.formats?.length ?? 0) > 1}
  <label class="format-select" title="Media format">
    <span class="muted">Format</span>
    <select
      aria-label="Media format"
      value={store.formatIdForDisplay(track) ?? ''}
      onchange={(event) => void store.selectCurrentFormat(event.currentTarget.value)}
    >
      {#each track.formats ?? [] as format (format.id)}
        <option value={format.id}>{format.label}</option>
      {/each}
    </select>
  </label>
{/if}

<style>
  .format-select {
    display: inline-flex;
    align-items: center;
    gap: 0.35rem;
    font-size: 0.72rem;
  }

  select {
    font-size: 0.72rem;
    padding: 0.12rem 0.3rem;
  }
</style>
