<script lang="ts">
  import { tick } from 'svelte';
  import type { AppStore } from '../store.svelte';
  import CacheSection from './CacheSection.svelte';

  let { store }: { store: AppStore } = $props();

  const libraryActive = $derived(store.view.kind === 'library');
  const queueActive = $derived(store.view.kind === 'queue');
  const historyActive = $derived(store.view.kind === 'history');
  const localCount = $derived(store.filteredLocalPlaylists.length);

  let createLocalInput: HTMLInputElement | undefined = $state();
  let importInput: HTMLInputElement | undefined = $state();

  $effect(() => {
    if (store.createLocalPlaylistOpen) {
      void tick().then(() => createLocalInput?.focus());
    }
  });

  function openLiked(): void {
    store.openLibrary();
    store.setFilter('liked');
  }

  async function createLocal(): Promise<void> {
    const name = store.createLocalPlaylistName.trim();
    if (!name) return;
    if (await store.createLocalPlaylist(name)) {
      store.closeCreateLocalPlaylist();
    }
  }

  async function importOpml(event: Event): Promise<void> {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    try {
      const opml = await file.text();
      await store.importLocalPlaylist(opml);
    } catch {
      store.notify('error', 'Could not read the OPML file.');
    } finally {
      input.value = '';
    }
  }
</script>

<aside class="sidebar" class:focused={store.focus === 'sidebar'} aria-label="Library navigation">
  <div class="brand">
    <span class="mark" aria-hidden="true">♪</span>
    <span class="name">recvrd</span>
    <span class="connection" class:online={store.connection === 'online'} title={store.connection}>
      ●
    </span>
  </div>

  <nav>
    <button
      class="nav-item"
      class:active={libraryActive}
      aria-current={libraryActive ? 'page' : undefined}
      onclick={() => store.openLibrary()}
    >
      <span aria-hidden="true">▤</span> Library
    </button>
    <button class="nav-item" onclick={openLiked}>
      <span aria-hidden="true">♥</span> Liked Music
    </button>
    <button
      class="nav-item"
      class:active={queueActive}
      aria-current={queueActive ? 'page' : undefined}
      onclick={() => store.openQueue()}
    >
      <span aria-hidden="true">☰</span> Queue
      <span class="count">{store.queue?.items.length ?? 0}</span>
    </button>
    <button
      class="nav-item"
      class:active={historyActive}
      aria-current={historyActive ? 'page' : undefined}
      onclick={() => void store.openHistory()}
    >
      <span aria-hidden="true">◷</span> Recently played
    </button>
  </nav>

  <div class="playlists">
    <div class="section-title">
      <span>Local playlists</span>
      <span class="section-actions">
        <button
          class="refresh"
          aria-label="New local playlist"
          title="New local playlist"
          onclick={() => store.openCreateLocalPlaylist()}
        >
          +
        </button>
        <button
          class="refresh"
          aria-label="Import OPML"
          title="Import OPML"
          onclick={() => importInput?.click()}
        >
          ⇧
        </button>
        <input
          bind:this={importInput}
          class="import-input"
          type="file"
          accept=".opml,application/xml,text/xml"
          aria-label="Import OPML file"
          onchange={importOpml}
        />
      </span>
    </div>
    {#if store.createLocalPlaylistOpen}
      <form
        class="inline-local-form"
        onsubmit={(event) => {
          event.preventDefault();
          void createLocal();
        }}
      >
        <input
          bind:this={createLocalInput}
          value={store.createLocalPlaylistName}
          oninput={(event) => (store.createLocalPlaylistName = event.currentTarget.value)}
          placeholder="Local playlist name"
          aria-label="New local playlist name"
          maxlength="150"
        />
        <button type="submit" class="accent" disabled={!store.createLocalPlaylistName.trim()}>
          Create
        </button>
        <button type="button" onclick={() => store.closeCreateLocalPlaylist()}>Cancel</button>
      </form>
    {/if}
    <div class="list local-list">
      {#if store.localPlaylistsLoading && store.localPlaylists.length === 0}
        {#each [1, 2] as item (item)}
          <div class="skeleton playlist-skeleton" style:width={`${70 + item * 5}%`}></div>
        {/each}
      {:else if store.filteredLocalPlaylists.length === 0}
        <p class="muted empty">
          {store.filter ? 'No local playlist matches the filter.' : 'No local playlists.'}
        </p>
      {:else}
        {#each store.filteredLocalPlaylists as playlist, index (playlist.id)}
          {@const active =
            store.view.kind === 'local-playlist' && store.view.id === playlist.id}
          <button
            class="playlist"
            class:active
            class:selected={store.focus === 'sidebar' && index === store.sidebarSelection}
            aria-current={active ? 'page' : undefined}
            title={`${playlist.name} — Local playlist`}
            onclick={() => {
              store.selectSidebar(index);
              void store.openLocalPlaylist(playlist.id, playlist.name);
            }}
          >
            <span class="playlist-name">{playlist.name}</span>
            <span class="playlist-sub">
              Local playlist
              {#if playlist.item_count !== undefined}
                · {playlist.item_count} tracks
              {/if}
            </span>
          </button>
        {/each}
      {/if}
    </div>
    <div class="section-title provider-playlists">
      <span>Playlists</span>
      <button
        class="refresh"
        aria-label="Reload playlists"
        title="Reload playlists"
        onclick={() => store.loadPlaylists()}
      >
        ↻
      </button>
    </div>
    <input
      type="search"
      value={store.filter}
      placeholder="Filter playlists"
      aria-label="Filter playlists"
      oninput={(event) => store.setFilter(event.currentTarget.value)}
    />

    <div class="list">
      {#if store.playlistsLoading && store.playlists.length === 0}
        {#each [1, 2, 3, 4] as item (item)}
          <div class="skeleton playlist-skeleton" style:width={`${70 + item * 5}%`}></div>
        {/each}
      {:else if store.filteredPlaylists.length === 0}
        <p class="muted empty">
          {store.filter ? 'No playlist matches the filter.' : 'No playlists loaded.'}
        </p>
      {:else}
        {#each store.filteredPlaylists as playlist, index (playlist.id)}
          {@const active =
            store.view.kind === 'playlist' &&
            store.view.id === playlist.id &&
            store.view.provider === store.activeProvider}
          <button
            class="playlist"
            class:active
            class:selected={store.focus === 'sidebar' && localCount + index === store.sidebarSelection}
            aria-current={active ? 'page' : undefined}
            title={`${playlist.name} — ${playlist.subtitle}`}
            onclick={() => {
              store.selectSidebar(localCount + index);
              void store.openListedPlaylist(playlist);
            }}
          >
            <span class="playlist-name">{playlist.name}</span>
            <span class="playlist-sub">
              {playlist.subtitle}
              {#if active && store.playlist}
                · {store.playlist.tracks.length} tracks
              {/if}
            </span>
          </button>
        {/each}
      {/if}
    </div>
  </div>

  <div class="downloads" aria-label="Download status">
    <span>Downloads</span>
    <span class="muted">
      {store.status?.downloads.active ?? 0} active ·
      {store.status?.downloads.queued ?? 0} queued
      {#if (store.status?.downloads.failed ?? 0) > 0}
        · <span class="failed">{store.status?.downloads.failed} failed</span>
      {/if}
    </span>
  </div>

  <CacheSection {store} />
</aside>

<style>
  .sidebar {
    width: 16.5rem;
    flex: none;
    display: flex;
    flex-direction: column;
    min-height: 0;
    border-right: 1px dashed var(--border);
    background: color-mix(in srgb, var(--bg-raised) 33%, transparent);
    backdrop-filter: blur(4px);
  }

  .sidebar.focused {
    box-shadow: inset 2px 0 0 var(--accent-2);
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.85rem 1rem 0.7rem;
    font-weight: 700;
    letter-spacing: 0.04em;
    color: var(--accent);
    text-shadow: 0 0 8px color-mix(in srgb, var(--accent) 45%, transparent);
  }

  .mark {
    display: grid;
    place-items: center;
    width: 1.6rem;
    height: 1.6rem;
    border-radius: 4px;
    background: linear-gradient(135deg, var(--accent), var(--accent-2));
    color: var(--bg);
    font-size: 0.9rem;
  }

  .name {
    flex: 1;
  }

  .connection {
    color: var(--danger);
    font-size: 0.7rem;
  }

  .connection.online {
    color: var(--success);
  }

  nav {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
    padding: 0.25rem 0.6rem 0.6rem;
    border-bottom: 1px dotted var(--accent);
  }

  .nav-item {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    border: none;
    background: transparent;
    text-align: left;
    padding: 0.42rem 0.55rem;
    border-radius: 4px;
    font-size: 0.84rem;
    color: var(--fg-muted);
  }

  .nav-item:hover {
    background: color-mix(in srgb, var(--bg-raised) 33%, transparent);
    color: var(--accent);
    text-shadow: 0 0 8px var(--accent);
  }

  .nav-item.active {
    background: color-mix(in srgb, var(--bg-raised) 70%, transparent);
    color: var(--accent);
    box-shadow: inset 2px 0 0 var(--accent);
    text-shadow: 0 0 8px color-mix(in srgb, var(--accent) 55%, transparent);
  }

  .count {
    margin-left: auto;
    font-size: 0.72rem;
    color: var(--fg-muted);
  }

  .playlists {
    flex: 1;
    display: flex;
    flex-direction: column;
    min-height: 0;
    padding: 0.6rem;
    gap: 0.45rem;
  }

  .section-title {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 0.7rem;
    text-transform: uppercase;
    letter-spacing: 0.1em;
    color: var(--fg-muted);
    padding: 0 0.2rem;
  }

  .provider-playlists {
    margin-top: 0.4rem;
    padding-top: 0.5rem;
    border-top: 1px dotted var(--border);
  }

  .section-actions {
    display: flex;
    align-items: center;
    gap: 0.1rem;
  }

  .import-input {
    display: none;
  }

  .inline-local-form {
    display: flex;
    flex-wrap: wrap;
    gap: 0.3rem;
  }

  .inline-local-form input {
    min-width: 0;
    flex: 1;
    font-size: 0.76rem;
    padding: 0.3rem 0.45rem;
  }

  .inline-local-form button {
    padding: 0.15rem 0.45rem;
    font-size: 0.7rem;
  }

  .local-list {
    flex: 0 0 auto;
    max-height: 10rem;
  }

  .refresh {
    border: none;
    background: transparent;
    color: var(--fg-muted);
    padding: 0 0.2rem;
    font-size: 0.9rem;
  }

  .refresh:hover {
    color: var(--accent-2);
  }

  input[type='search'] {
    font-size: 0.78rem;
    padding: 0.35rem 0.55rem;
  }

  .list {
    flex: 1;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 0.1rem;
    min-height: 0;
  }

  .playlist {
    display: flex;
    flex-direction: column;
    gap: 0.1rem;
    border: none;
    background: transparent;
    text-align: left;
    padding: 0.35rem 0.5rem;
    border-radius: 6px;
    min-width: 0;
  }

  .playlist:hover {
    background: color-mix(in srgb, var(--selection) 70%, transparent);
  }

  .playlist.active {
    background: var(--selection);
  }

  .playlist.selected:not(.active) {
    background: color-mix(in srgb, var(--selection) 70%, transparent);
    box-shadow: inset 2px 0 0 var(--accent-2);
  }

  .playlist-name {
    font-size: 0.82rem;
    color: var(--fg);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .playlist.active .playlist-name {
    color: var(--accent);
    text-shadow: 0 0 6px color-mix(in srgb, var(--accent) 45%, transparent);
  }

  .playlist-sub {
    font-size: 0.68rem;
    color: var(--fg-muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .playlist-skeleton {
    height: 1.6rem;
    margin: 0.2rem 0.5rem;
  }

  .empty {
    font-size: 0.76rem;
    padding: 0.4rem 0.5rem;
  }

  .downloads {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
    padding: 0.55rem 0.8rem;
    border-top: 1px dashed var(--border);
    font-size: 0.68rem;
    color: var(--fg);
  }

  .downloads .muted {
    font-size: 0.68rem;
  }

  .failed {
    color: var(--danger);
  }

  @media (max-width: 800px) {
    .sidebar {
      width: 12.5rem;
    }
  }
</style>
