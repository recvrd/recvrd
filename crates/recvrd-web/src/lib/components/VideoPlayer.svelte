<script lang="ts">
  import type { AppStore } from '../store.svelte';

  let { store }: { store: AppStore } = $props();

  let error = $state<string | null>(null);
</script>

{#if store.videoOpen && store.videoTrack && store.videoFormat && store.videoUrl}
  <div
    class="video-backdrop"
    role="presentation"
    onclick={(event) => {
      if (event.target === event.currentTarget) store.closeVideo();
    }}
  >
    <div class="video-dialog" role="dialog" aria-modal="true" aria-label="Video player">
      <header>
        <div class="video-title">
          <strong>{store.videoTrack.title}</strong>
          <span class="muted">{store.videoFormat.label}</span>
        </div>
        <button
          class="close"
          aria-label="Close video player"
          title="Close video player"
          onclick={() => store.closeVideo()}
        >
          ×
        </button>
      </header>
      {#if error}
        <p class="video-error" role="alert">{error}</p>
      {/if}
      <!-- svelte-ignore a11y_media_has_caption -->
      <video
        controls
        autoplay
        playsinline
        preload="metadata"
        src={store.videoUrl}
        onplaying={() => (error = null)}
        onerror={() => (error = 'The video could not play. Check the source or offline cache.')}
      ></video>
    </div>
  </div>
{/if}

<style>
  .video-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 1.5rem;
    background: rgb(3 8 18 / 88%);
    backdrop-filter: blur(4px);
  }

  .video-dialog {
    width: min(72rem, 100%);
    display: flex;
    flex-direction: column;
    gap: 0.6rem;
    padding: 0.75rem;
    border: 1px solid var(--accent-2);
    border-radius: 8px;
    background: var(--bg-raised);
    box-shadow: 0 24px 80px rgb(3 8 18 / 70%);
  }

  header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 1rem;
  }

  .video-title {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
    min-width: 0;
  }

  .video-title strong {
    color: var(--accent);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .close {
    padding: 0.1rem 0.55rem;
  }

  video {
    width: 100%;
    max-height: 75vh;
    background: #000;
    border-radius: 4px;
  }

  .video-error {
    margin: 0;
    color: var(--danger);
    font-size: 0.8rem;
  }
</style>
