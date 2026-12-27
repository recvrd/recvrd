# Architecture

## Goals

- A single long-running daemon owns playback, queue, downloads and auth state.
- Clients (web UI, terminal client, MCP proxy, MPRIS) are thin and stateless.
- The HTTP/JSON/SSE API is the contract between the daemon and clients.
- The daemon works headless: no terminal, window or interactive prompt required.
- Media controls work through MPRIS; deployment works through systemd/Nix.

## Process model

`recvrd serve` starts one process with:

- a multi-threaded Tokio runtime and one HTTP listener;
- one audio sink and one queue service;
- one download manager;
- one event bus;
- one MPRIS/D-Bus client when enabled.

The daemon binds to `127.0.0.1:8080` by default and shuts down gracefully on
SIGINT/SIGTERM. Shutdown ends open SSE streams and closes remaining
connections after five seconds. State is owned by the daemon, not by an
individual client.

## Components

| Component | Status | Responsibility |
| --- | --- | --- |
| `crates/recvrd` | Current | CLI, HTTP/SSE server, MPRIS integration, MCP proxy entrypoint |
| `recvrd-core` | Current (#6/#7) | Auth, config, paths, queue/playback and event bus |
| `recvrd-api` | Current (#11) | Shared DTOs, event types and generated TypeScript |
| `crates/recvrd-web` | Current (#14–#17) | Svelte 5 web UI (embedded at build time) |
| `crates/recvrd-client` | Current | HTTP and SSE client shared by the terminal client and MCP |
| `crates/recvrc` | Current | Terminal client (`recvrc`) |
| `crates/ytpapi2` | Current | YouTube Music API client |
| `crates/provider-youtube` | Current | YouTube Music provider: API client, cover fetcher, downloads |
| `crates/provider-rss` | Current | RSS provider: feed parser, store, fetcher, downloader |
| `crates/provider-podverse` | Current | Podverse provider: channel search, item metadata, fetcher, downloader |
| `crates/provider-local` | Current | Local-files provider: directory scan and read-only playlist |
| `crates/provider-tidal` | Current | TIDAL provider: device login, search, playlists, favorites, stream resolution |
| `crates/player` | Current | Audio decoding/playback |
| `crates/database` | Current | Local download database |
| `crates/download-manager` | Current | Download queue |

| `crates/common-structs` | Current | Shared status types |

## Scrobbling

The daemon sends music plays to Last.fm and ListenBrainz when their config
sections are enabled. The playback service emits a now-playing event when a
music track starts. It emits a scrobble after half the track or four
minutes, whichever comes first. RSS episodes do not scrobble. Each worker
keeps failed and offline scrobbles in memory and retries them.

## Data flow

```
client ──REST──▶ daemon ──command──▶ core service ──▶ event bus
                    ▲                                  │
                    └──────── snapshot ◀───────────────┘
                                                       │
web / TUI / MCP ◀───────── SSE ─────────────────────────┘
                                                       │
                                                     MPRIS
```

Commands are validated, applied to the core state, and then published as typed
events. New SSE clients receive a snapshot followed by incremental events.
Clients render from the snapshot/event stream and never poll for the current
track.

The web UI is a Svelte 5 app. It is built with Vite and embedded into the
daemon with `rust-embed`. The daemon serves it at `/` with a client-side
routing fallback. See [docs/web.md](web.md).

## State and storage

- **Config**: `config.toml` under the XDG config directory.
- **Auth**: `headers.txt` (`Cookie` + `User-Agent`) and optional
  `account_id.txt`; never committed or logged.
- **Cache**: downloaded audio and `<id>.json` files, `covers/<id>.jpg` cover
  art and `db.bin`. Audio files are provider-scoped: `downloads/<provider>/`
  and `covers/<provider>/`. A download keeps the extension its backend
  reports: `mp4` for YouTube, `mp3`, `m4a`, `ogg` or `flac` for RSS.
- **RSS feeds**: `rss-feeds.json` in the data directory. It holds feed URLs,
  ETags, Last-Modified values and the episode index.
- **Local playlists**: `playlists.json` in the state directory. It holds
  daemon-local playlists with full track entries, so they survive a provider
  change. The daemon writes it atomically. OPML 2.0 export and import shares
  them; imported URLs are redacted and XML DTDs/entities are rejected.
- Runtime state: queue, current index, current position, per-track positions,
  volume, shuffle/repeat, written atomically after commands, periodically while
  the daemon runs and on shutdown, then restored on startup (invalid state is
  quarantined as `state.json.bad`).

The daemon uses the `com/suorcd/recvrd` directories. On the first start it
moves the `com/suorcd/ytermusicd` directories to the new paths. It falls back
to the upstream `com/ccgauche/ytermusic` headers file with a warning.

## Downloads

The daemon owns a `DownloadManager` with `parallel_downloads` workers. In
`download` mode, playing a playlist or track and enqueueing a track records the
metadata and adds the audio to the download queue for providers that support
downloads (YouTube Music, RSS and Podverse). Playing a playlist pre-caches only
the current track and the next track. The daemon queues later tracks as
playback advances, so a large feed does not start hundreds of downloads.
`stream` mode, TIDAL and Local files never queue downloads. Playback waits for
the cache file to appear and starts automatically when the manager emits
`Downloaded`; failures skip to the next track and surface an error event. The
manager coalesces download progress updates and the playback service publishes
one `DownloadStatus` event per change without a full queue snapshot. `/api/status`
reports queued/active/completed/retrying/failed counts, and `/api/downloads/retry`
re-queues a failed track. The web UI and MCP proxy never download directly.

## Playlist edits

The daemon sends playlist changes through the authenticated YouTube Music
`playlist/create`, `browse/edit_playlist` and `playlist/delete` endpoints.
Remove and move actions need each playlist item's `setVideoId`. The daemon
fetches the playlist before an edit, maps the requested index to that ID and
returns the new track list.

The API rejects invalid titles, video IDs and indices before it sends an
upstream request. An expired session or a rate limit returns an actionable
message. A failed upstream edit does not change local playback state.

## RSS provider

`crates/provider-rss` follows RSS 2.0 and Atom feeds with the `rss`
provider ID. A feed is a playlist and its episodes are tracks. The
provider parses feeds with `quick-xml`, stores feed URLs with ETags and
Last-Modified values in `rss-feeds.json`, and refreshes with conditional
GETs. An episode ID is the first 32 hex characters of the SHA-256 hash
of its GUID or enclosure URL, so a refresh never duplicates an episode.
Enclosures download through the same manager as YouTube tracks. The
extension comes from the MIME type or URL suffix: `mp3`, `m4a`, `ogg`,
`flac`, `mp4` or `webm`. The provider also reads `podcast:alternateEnclosure`
and its `podcast:source` URI. An episode with several formats exposes a
`formats` list. Playback decodes audio with rodio. The web UI renders video.
RSS feeds are read-only: playlist edits stay on YouTube. The daemon refreshes
all feeds at startup and exposes feed management at `/api/rss/feeds`.

## Podverse provider

`crates/provider-podverse` follows a configured Podverse API with the
`podverse` provider ID. A channel is a playlist and its items are tracks.
Search uses the instance's Podcast Index proxy and keeps only `music` feeds.
A search result carries a Podcast Index ID, so the provider resolves it to
the Podverse channel ID before it reads the items. The provider adds a
`TrackSource` with the enclosure URL, MIME type, byte length and media kind.
It maps every item enclosure and enclosure source to a `MediaFormat`. It also
adds `TrackMetadata` with the channel, feed, publication and season fields.
`GET /api/tracks/podverse/{track_id}` returns the full item description. The
provider is hidden unless `podverse.base_url` is set. Podverse channels are
read-only.

## TIDAL provider

`crates/provider-tidal` wraps the `tidalrs` client with the `tidal`
provider ID. It uses the unofficial TIDAL v1 API. The user supplies the
client credentials in config. Recvrd ships no default pair. The provider
is hidden until both values are set. Construction reads the saved session
file and makes no network call. The first login, catalog or play call
reaches the network.

Login uses the OAuth device flow. The device login endpoint accepts only
a limited-input-device client. A TIDAL developer portal app is not a
limited-input-device client. The daemon polls TIDAL while the user
approves the code. The refresh token lives in the state directory with
owner-only permissions. A token refresh rewrites the session file.

Search returns tracks and albums. Albums and TIDAL playlists appear as
playlist entries. The library lists favorite tracks first, then the user
playlists. TIDAL playlists are read-only. A like adds or removes a
favorite track.

A TIDAL track carries no stream source. Stream URLs expire. The playback
service asks the provider for a fresh source at play time. Queue state
and local playlists never hold a signed URL. Quality defaults to
`LOSSLESS` and falls back to a lower tier. TIDAL can choose a lower tier
without an error. The daemon logs the served tier. Hi-res DASH playback
is later work. TIDAL audio never enters the download cache. Offline mode
refuses TIDAL tracks.

## Playback

The daemon plays one track at a time through a dedicated audio thread. A
cache file is played when one exists. Otherwise the provider's playback mode
decides what happens:

- `download` waits for the download manager and starts the file when it is
  ready.
- `stream` opens the remote source through `stream-download` and keeps no
  cache.
- `stream_then_download` opens the remote source and queues the cache
  download. If the stream cannot open, it falls back to the download queue.

The stream reader is opened on the async runtime; the audio thread receives an
open blocking reader and performs no network I/O. Modes and their defaults are
recorded in
[0006 — Playback modes and the settings file](decisions/0006-playback-modes.md).
Runtime choices live in `$XDG_CONFIG_HOME/recvrd/settings.toml`.

A local playlist play replaces the queue and starts the first playable track.
The daemon skips tracks from unconfigured providers and missing local files. In
offline mode, it also skips uncached remote tracks. Each track uses its provider
playback mode.

Audio formats play through the daemon audio output. The web UI renders video
formats in a video element. For a track with a separate audio format, the
video element renders the picture muted while the daemon audio keeps running
on the same clock, so opening or closing video never switches the audible
stream. Video-only tracks play their own audio in the video element.
`POST /api/mute` silences or restores the daemon output without changing the
logical volume. The Linux output applies volume and mute in its PipeWire
callback with small buffers and short fades, so the ring buffer stays live and
changes take effect quickly. `POST /api/play/format` switches the current
track to one of its formats in place and keeps the queue and position.
`GET /api/tracks/{provider}/{track_id}/media` serves a cached file with HTTP
Range support or redirects to the remote source. The media route is the base
for video playback, live TV streams and HDHomeRun DVR files. A track format
has a stable ID, a label, a source, a media kind and optional quality fields.
The daemon keeps queue, history and audio state. The browser owns video
rendering and video-only audio playback.

Offline mode changes queue behavior. While it is on, the service only starts
cached tracks. It skips an uncached track like a failed download. When the mode
turns on, it stops an uncached current track and advances to the next cached
track. When no cached track remains, playback stops. Next and previous land on
cached tracks only. Explicit play of an uncached track fails. Repeat-one never
restarts an uncached track. A track counts as cached with a valid key and a
non-empty audio file.

The switch lives in `settings.toml` and survives a restart. Enabling it stops
and clears in-flight downloads and resets their queue status. The daemon skips
the RSS refresh and restored download queue at startup while offline. The
YouTube client is created lazily: startup does not fetch the homepage, and
turning the switch off creates the client without a restart. Cover art uses
only cached files while offline. Server routing returns cached library,
playlist, search and track data without provider calls; anything that needs a
network provider returns 409 `offline_unavailable`. The Local files provider
keeps its normal routes because its tracks are already on disk.

## API

The full contract and curl examples live in [docs/api.md](api.md). DTOs come
from `recvrd-api`, which also generates the TypeScript bindings consumed by
the web UI and MCP proxy.

- REST: status, providers, playlists, playlist edits, playlist detail, local
  playlists, search, track detail, cover art, queue CRUD/reorder, play
  playlist/track, pause/resume, next/previous, volume, seek, shuffle, repeat.
- Every command returns the updated `Status` or `Queue`, so clients can render
  without waiting for the event stream.
- SSE: an initial snapshot followed by playback, queue, download, track-ended,
  error and library events. Event ids are monotonic and a 256-event ring
  supports `Last-Event-ID` replay; stale clients get a fresh snapshot. Snapshot
  resends for one lagging client are spaced by at least one second.
- Handler errors use one JSON envelope. Framework-level rejections (unknown
  routes, unsupported methods and malformed JSON or query strings) keep their
  standard status codes and may have plain-text or empty bodies. The API is
  loopback-only by default and does not enable wildcard CORS.

## Terminal client

`recvrc` is a thin client of the daemon. It uses `recvrd-api` DTOs
and `recvrd-client` for REST and SSE. It does not read cookies, the database
or the player. The daemon owns all state.

The client shows the library, one playlist, the queue, search, the now-playing
bar and cover art. It supports vim keys and mouse actions. It reconnects with
backoff and sends `Last-Event-ID` to replay missed events. See [tui.md](tui.md).

The MCP proxy uses the same `recvrd-client` layer. A new daemon endpoint
needs one client method, and both clients can use it.

## Media controls (MPRIS)

On Linux the daemon starts a `souvlaki` MPRIS client on a dedicated thread when
`dbus = true` (the default). Clients see the identity and display name
`recvrd`. `playerctl -l` lists it while the daemon runs.

- Supported: play/pause/toggle, next, previous, stop, seek forward/backward by
  the requested amount, set position and set volume.
- Metadata and playback progress come from the event bus, so shell widgets and
  the HTTP API always agree.
- Cover art comes from the cover cache. The daemon fetches the image in the
  background and sends a `file://` URI in `mpris:artUrl`.
- `OpenUri` and `Raise` are explicitly ignored (logged at info/debug level)
  instead of panicking: the daemon has no window to raise and does not accept
  arbitrary URIs.
- If D-Bus is unavailable, startup logs a warning and the daemon continues
  headless; the HTTP API and playback are unaffected. Set `dbus = false` to
  skip MPRIS entirely.
- Non-Linux platforms compile a no-op MPRIS stub; no winit window is required.

## MCP

`recvrd mcp` is a stdio proxy to the REST API. It uses `rmcp` and holds no
playback state. The proxy has 47 tools: search, channel and playlist metadata,
track detail, playback modes, playlist edits, local playlist CRUD, track edits,
playback and OPML export/import, playback transport, seek, shuffle, repeat,
queue management, queue add, now playing, volume, download status and RSS feed
management. It reads the daemon URL from `--url` or
`RECVRD_URL`, applies a 30-second timeout, and exits when stdin closes. See
[docs/mcp.md](mcp.md). Lyrics and HTTP transport are post-v1.

## Security

- Cookies/SAPISID must never appear in logs or API responses.
- The API binds to loopback unless explicitly configured otherwise.
- The systemd unit runs as a user service with hardening.
- MCP is a local stdio proxy; it holds no playback state.

## Decisions

Initial decisions are recorded in [docs/decisions](decisions/):

- the daemon owns playback/queue state;
- the API is loopback-only by default;
- the web UI uses Svelte + Vite + TypeScript by default;
- the terminal client is a daemon client, not a standalone player.

## Open questions

- v1 playlist editing scope (#19).
- Upstream fork/PR strategy (#5).
