<script lang="ts">
  import type { TidalLoginStatus } from '@api/TidalLoginStatus';

  let {
    login,
    onlogin,
    onlogout,
  }: {
    login: TidalLoginStatus | null;
    onlogin: () => void;
    onlogout: () => void;
  } = $props();
</script>

{#if login}
  <div class="tidal-banner" role="alert">
    {#if login.state === 'pending'}
      <strong>TIDAL login waits for approval.</strong>
      <span>
        Open
        {#if login.verification_url}
          <a href={login.verification_url} target="_blank" rel="noreferrer">
            {login.verification_url}
          </a>
        {/if}
        and enter the code <code>{login.user_code}</code>.
      </span>
      {#if login.expires_in_secs != null}
        <span class="muted">The code expires in {login.expires_in_secs} seconds.</span>
      {/if}
    {:else if login.state === 'logged_in'}
      <span>TIDAL is logged in.</span>
      <button onclick={onlogout}>Log out of TIDAL</button>
    {:else}
      <strong>TIDAL login is required.</strong>
      {#if login.message}
        <span>{login.message}</span>
      {/if}
      <button onclick={onlogin}>Log in to TIDAL</button>
    {/if}
  </div>
{/if}

<style>
  .tidal-banner {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 0.45rem 0.8rem;
    padding: 0.6rem 1rem;
    border-bottom: 1px solid var(--border);
    background: var(--bg-raised);
    color: var(--fg);
    font-size: 0.82rem;
  }

  code {
    color: var(--accent-2);
    font-size: 1rem;
    letter-spacing: 0.08em;
  }

  a {
    color: var(--accent-2);
  }

  .muted {
    color: var(--fg-muted);
  }

  button {
    cursor: pointer;
  }
</style>
