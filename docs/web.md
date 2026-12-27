# Web UI

The web UI is a Svelte 5, Vite and TypeScript app in
`crates/recvrd-web`. It uses the REST and SSE API only. It keeps no state
of its own that the daemon does not own.

## Development

```sh
nix develop
just web-install
just web
```

Vite serves the app at `http://127.0.0.1:5173` and proxies `/api` to
`http://127.0.0.1:8080`. Start the daemon in another shell:

```sh
just dev
```

Type-check and build:

```sh
just web-check
# or
cd crates/recvrd-web
npm run check
npm run build
```

## Production serving

The daemon embeds `crates/recvrd-web/dist` at build time with `rust-embed`.
It serves the app at `/` and falls back to `index.html` for client-side routes.
Unknown files under `/assets/` return 404. Unknown `/api` paths return 404 and
never return `index.html`.

The build script writes a placeholder `dist/index.html` when no web build
exists. This keeps `cargo check` and `cargo test` working on a fresh checkout.
Run `npm run build` to replace the placeholder with the real app. The Nix
package and release workflow build the web UI before the Rust binary, so their
artifacts contain the real app.

## Views and state

- **Library** shows the playlist collection, a reload button and a create form.
- **Local playlists** in the sidebar lists daemon-local playlists with actions
  to create one and import an OPML file.
- **Playlist** shows the track table, playlist actions and track edit actions.
  Local playlists use the same view with provider-neutral actions.
- **Queue** shows current and upcoming tracks.
- **Search** is a modal palette.
- **Now playing** shows the current track, cover art, controls, seek, volume,
  playback source and download state.
- **Full player** shows the large cover, track metadata, links and the full
  description when the provider serves one. A visualizer toggle shows a live
  64-band spectrum from the daemon. The choice is stored in `localStorage`
  under `recvrd.visualizer`.

The top bar has a provider selector. It lists every provider from
`GET /api/providers`. The choice is stored in `localStorage` under
`recvrd.provider`, and library and search requests use it. The web UI
reads the old `ytermusicd.provider` key when the new key is absent.

A provider playlist belongs to one provider. Its view is bound to that
provider.
The URL records the provider and ID as `#/playlist/<provider>/<id>`. When
you open that URL, the web UI selects the provider and loads the playlist.
A legacy `#/playlist/<id>` URL uses the stored provider. A YouTube playlist
ID stays on YouTube, even when the URL or a stale list names another
provider. Changing the provider selector closes an open provider playlist
and shows the new provider library.

Daemon-local playlists are provider-neutral. Their URL is
`#/local-playlist/<id>`, and the view stays open across provider changes.
Tracks from every provider render in one table, and per-track like actions
follow the track's own provider capabilities.

The player layout key uses the same `recvrd.*` and `ytermusicd.*` pattern.
The library header shows the active provider name. Actions a provider does
not support are hidden: the *New playlist* button and the playlist edit
actions appear only when the active provider reports the matching
capability. The auth banner shows the auth state of the active provider.

Next to the provider selector, a playback mode selector appears when the
provider reports more than one mode. The label is *Download*, *Stream* or
*Stream + cache*. It changes at once and calls
`PUT /api/providers/{provider}/playback`; a failed request restores the old
choice and shows a toast. The selector is hidden for YouTube, which supports
only downloads. The choice is stored by the daemon in
`$XDG_CONFIG_HOME/recvrd/settings.toml`, not in the browser.

The top bar also has a manual offline toggle. It reads *online* or *offline
mode* and calls `PUT /api/offline`. Offline mode is distinct from the
daemon-unreachable banner: a lost event stream still shows the connection
banner, while the switch is a deliberate content choice. While offline, the
library and search show cached content only, and uncached rows are dimmed
with an info button. The Local files provider stays available because its
tracks are already on disk. The button opens an in-app explanation for
`offline_unavailable`; it never opens an external link, which would fail
while offline. Queue rows that are not cached are dimmed too.

With the RSS provider active, the library shows *Add feed* and *Refresh
feeds* in the header, and each feed card has *Refresh* and *Remove*
actions. A feed is a playlist: open it to see its episodes, and play or
queue them like any other track.

With the Podverse provider configured, it appears in the selector. Search
returns music channels as playlists, with the author and item count. Open a
channel to see its items as tracks. Track metadata appears in search results,
the queue and the full player: channel, season and episode, year and genre.
The full player loads `GET /api/tracks/{provider}/{track_id}` when the track
belongs to Podverse and shows the description in a collapsible block. Search
and queue responses never include the full description.

Podcast episodes can offer more than one media format. For example, a Jupiter
Broadcasting feed exposes an audio file and an MP4 video file. The playlist
header shows a *Format* selector when its tracks have both audio and video
formats. The selector sets the default format for a track play. The track menu
lists a *Play* action for each format. A badge on the track shows the format
count.

The now-playing bar and the full player show a *Format* selector for the
current track. Select a video format to open the video dialog. Select an audio
format to close it. The daemon switches the current track source in place
through `POST /api/play/format`. Playback keeps its queue and position, so
the track does not restart.

The video dialog uses native video controls and the media route
`GET /api/tracks/{provider}/{track_id}/media?format=...`. While the video
buffers, it plays muted at the daemon position, corrects small drift by seeking
or briefly changing its muted playback rate, and the daemon audio continues.
When the video is ready, the daemon mutes its output and the video audio takes
over at the same clock position. The daemon audio keeps running on the audio
format, so its position stays in step with the video and the saved position
keeps advancing. The video element plays the format picture and audio
together, so they stay in sync. It starts at the current playback position.
The video volume follows the daemon volume. A cached file plays with Range
seeks. A remote format redirects to its source. The web UI queues a cache
download when the provider mode is *Download* or *Stream + cache* and the user
is online. The video dialog shows a clear error when playback fails.

Closing the dialog unmutes the daemon audio and hides the video. The audio
source is already playing, so the handoff has no pause or seek. Both the daemon
output and the video element fade briefly at the handoff so switching does not
click. Selecting an
audio format does the same. Native video play, pause and seek controls update
the daemon transport while the daemon output is muted. Closing the dialog
returns to the full player when it was open before the video. When a video
ends, the web UI advances to the next track. Playback moving to another track
closes the dialog. The daemon keeps the queue, history and audio state.

With the TIDAL provider configured, it appears last in the selector. A
banner offers the device login. It shows the verification link and code
while the login is pending. It shows a login error when TIDAL refuses the
client pair. It offers logout after login. Search returns tracks, albums
and playlists. The library lists favorite tracks first, then the user
playlists. TIDAL has no playback mode selector. It streams only.

A Podverse playlist shows *Also in RSS* when an RSS feed uses the same feed
URL. The search palette and playlist header show this action. Select the action
to open the RSS copy. The RSS and Podverse copies keep separate downloads,
positions and history.

The now-playing bar has two layouts:

- **compact** shows the track on the left, the transport above the seek bar,
  and the volume on the right.
- **terminal** shows a full-width seek bar, then the track, transport and
  volume in one row. The play button shows text and an icon.

Use the `terminal` or `bar` button in the now-playing bar to swap layouts. The
web UI stores the choice in `localStorage`.

The track table and the now-playing bar show cover art from
`/api/tracks/{provider}/{track_id}/cover`. A missing image leaves the placeholder visible.

The sidebar has a Cache section. It shows the download and cover cache sizes
from `GET /api/cache`. The scope selector picks `all`, `downloads`, or
`covers`, and the Clean button asks for confirmation before it calls
`POST /api/cache/clean`.

## Playlist editing

The library has a *New playlist* action. Enter a name and click *Create*.

The sidebar's *Local playlists* section has a *New local playlist* button and
an *Import OPML* button. Creating a local playlist opens an inline name form.
Import reads a local `.opml` file in the browser and sends its text to
`POST /api/local-playlists/import`. The toast opens the new playlist and warns
when entries were skipped.

A local playlist view has these actions:

- *Play all* replaces the queue with the playlist and starts the first
  playable track.
- *Add tracks* opens the search palette in add mode for the local playlist.
- *Rename* opens an inline name field.
- *Export OPML* downloads the OPML 2.0 file from
  `GET /api/local-playlists/{id}/opml`.
- *Delete* needs a second click on *Delete*.
- Right-click a track to move it or remove it from the local playlist.

Adding a track to a playlist uses one picker that lists both provider
playlists and local playlists. Choosing a local playlist calls the local
playlist track route and keeps the track DTO as returned by the provider.

The provider playlist view has these actions:

- *Rename* opens an inline name field.
- *Delete* needs a second click on *Delete*.
- *Add tracks* opens the search palette in add mode. Press Enter on a result to
  add the track. The palette stays open for more tracks.
- Right-click a track to move it up or down, or to remove it. The UI shows a
  confirmation bar before it removes a track.

The daemon returns the updated track list after each track edit. The UI replaces
the table from that response. The daemon rejects invalid titles, video IDs and
indices with an actionable message.

The store subscribes once to `/api/events`. It applies the snapshot and
incremental playback, queue, download, track-ended, error and library events.
The app reconnects with exponential backoff and sends `last_event_id` in the
query. The daemon also accepts the standard `Last-Event-ID` header. The
connection banner shows connecting, reconnecting and offline states. The retry
button replaces the stream.

While a track plays, the store tracks the last playback event. After 2 s
without one, it reads the status again. The daemon computes the live position,
so the seek bar advances. After 5 s without an event, the store rebuilds the
stream. Each silent rebuild doubles the wait, up to 60 s. A playback event
resets the wait to 5 s. A pause or stop also resets it.

Volume, seek, playback and queue actions update the view before the request
finishes. A failed request restores the previous state and shows a toast.

## Theme

`src/app.css` defines these tokens:

`--bg`, `--bg-raised`, `--bg-sunken`, `--fg`, `--fg-muted`, `--fg-bright`,
`--accent`, `--accent-2`, `--accent-3`, `--danger`, `--warning`, `--success`,
`--selection`, `--border`.

The font stack is `JetBrainsMono Nerd Font`, then `ui-monospace, monospace`.
The app loads no network fonts and uses no CDN.

## Keys and mouse

| Input | Action |
| --- | --- |
| `j` / `↓` | Next row |
| `k` / `↑` | Previous row |
| `g` `g` | First row |
| `G` | Last row |
| `Ctrl+D` / `Ctrl+U` | Half page down / up |
| `Tab` | Move focus between the sidebar and the main view |
| `1` / `2` | Show the library / queue |
| `J` / `K` | Move the selected queue item |
| `D` | Clear the queue after confirmation |
| `n` / `r` | Create / rename a playlist |
| `p` | Play the selected playlist |
| `a` | Add the selected track to a playlist |
| `t` | Retry the selected download |
| `s` / `R` | Toggle shuffle / cycle repeat |
| `o` | Switch the music provider |
| `+` / `-` | Volume up / down |
| `←` / `→` | Seek 5 seconds |
| `Ctrl+←` / `Ctrl+→` | Previous / next track |
| `/` or `Ctrl+K` | Open search |
| `Enter` | Play the selected item |
| `Space` | Play or pause |
| `x` | Queue the selected track last |
| `d` `d` | Remove the selected queue item |
| `?` | Open help |
| `Esc` | Close a panel |
| Click | Select a row |
| Double click | Play a track |
| Right click | Open the track menu |
| Drag | Move a queue item |

The track menu offers **Queue next** and **Queue last**. Queue next inserts the
track after the current track. Queue last appends it.

The track menu also offers **Like** or **Unlike** for YouTube Music tracks.
The marker updates at once. A failed request restores the previous marker.

**Geek stats** in the track menu or the full player opens the technical facts
for one track. It shows the provider key, source, local file, audio header,
playback mode and listen history. URL queries and tokens are removed.

Shortcuts do not run while an input has focus. The `?` overlay shows the same
table.

## Failure states

- The connection banner shows a lost event stream. The app retries the stream.
- The video dialog shows an error when the selected format cannot play. Check
  the remote source or the offline cache.
- The auth banner shows the `headers.txt` path and sign-in steps. It never
  shows cookie values.
- A download failure shows a *retry* action. The action calls
  `/api/downloads/retry`.
- An expired playlist edit session shows the auth banner. Update `headers.txt`
  and restart the daemon.
- API errors use one envelope and become dismissible toasts with an actionable
  message.
- A Svelte error boundary catches component failures and shows a retry button.

## Tests

```sh
cd crates/recvrd-web
npm test
```

Vitest and Testing Library cover the API client, the event stream, the store,
the keymap, the track table, the queue, now playing, search, media format
selection, the video dialog, the feedback banners and the app shell. The tests
use no network, audio device or daemon.
