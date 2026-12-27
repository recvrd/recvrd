# HTTP API

`recvrd serve` exposes a JSON API plus a Server-Sent Events (SSE) stream.
All request and response bodies use the DTOs from
[`crates/recvrd-api`](../crates/recvrd-api/src/lib.rs); TypeScript
bindings are generated from the same definitions in
[`crates/recvrd-api/bindings`](../crates/recvrd-api/bindings).

## Base URL and trust model

The default address is `http://127.0.0.1:8080`. Override it with `--bind`,
`--port`, `RECVRD_BIND` or `RECVRD_PORT`. The daemon serves the web UI
at `/` and the JSON API under `/api`. Client-side routes fall back to
`index.html`; unknown `/api` paths return 404.

The API is loopback-only by default and intentionally has no authentication:
any local process that can reach the port can control playback. Do not expose
it to a network without a reverse proxy that adds authentication and TLS. The
daemon does not enable permissive CORS.

## Errors

Daemon request handlers return errors in one envelope:

```json
{
  "error": {
    "code": "bad_request",
    "message": "position must be >= 0"
  }
}
```

| Code | HTTP status | Meaning |
| --- | --- | --- |
| `bad_request` | 400 | Invalid or out-of-range input |
| `auth_expired` | 401 | The provider session expired |
| `not_found` | 404 | Unknown playlist, feed, track or provider |
| `offline_unavailable` | 409 | The request needs a provider or uncached track while offline |
| `upstream_error` | 502 | Upstream provider request failed |
| `internal_error` | 500 | Local audio/daemon failure |

Framework-level rejections from the HTTP layer keep their standard status
code and may have an empty or plain-text body instead of the envelope. These
include unknown `/api` paths (404), unsupported methods (405), malformed query
strings (400), missing JSON content types (415) and invalid JSON bodies
(422). Clients should parse the envelope when present and fall back to the
HTTP status otherwise.

`auth_expired` describes a provider session, not the local API. The local
API has no authentication. YouTube Music search and playback still work with
an expired session; library reads and playlist edits fail until you refresh
`headers.txt` and restart the daemon. TIDAL rejects catalog and playback calls
after its session expires. The daemon clears an invalid TIDAL session and
marks the provider as expired. Log in to TIDAL again to restore the provider.

When the YouTube client is unavailable, the daemon has no live auth state.
The headers file state still appears in `GET /api/providers` and in
`GET /api/status` when YouTube Music is the default provider, but a provider
error returns 502 `upstream_error` rather than guessing that a network failure
is an expired session. Only the provider's own auth error returns 401
`auth_expired`. RSS and Local files have no auth state, so RSS failures always
return 502 and Local failures are local errors.

A public playlist still loads and plays without a session. The daemon
reports an expired session for an empty signed-out response that has
no playlist or album header, or that shows a page-level sign-in
prompt. A session that expires during pagination ends the load with
401 `auth_expired` instead of a cut list.

`GET /api/status` returns 200 with an `auth` object for the default provider
(`state` is `ok`, `missing`, `invalid` or `expired`), so clients can render an
actionable auth message. `GET /api/providers` carries the auth state of every
configured provider.

## Endpoints

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/api/status` | Daemon, auth, playback and queue summary |
| GET | `/api/providers` | Providers with capabilities, auth state and playback mode |
| PUT | `/api/providers/{provider}/playback` | Set a provider's playback mode (`{mode}`) |
| GET | `/api/providers/tidal/login` | Report the TIDAL login state |
| POST | `/api/providers/tidal/login` | Start a TIDAL device login |
| DELETE | `/api/providers/tidal/login` | Log out of TIDAL |
| GET | `/api/offline` | Report the manual offline switch |
| PUT | `/api/offline` | Turn offline mode on or off (`{enabled}`) |
| GET | `/api/playlists?provider=...` | Library playlists |
| POST | `/api/playlists` | Create a playlist |
| GET | `/api/playlists/{id}?provider=...` | Playlist metadata and tracks |
| PATCH | `/api/playlists/{id}` | Rename a playlist |
| DELETE | `/api/playlists/{id}` | Delete a playlist |
| POST | `/api/playlists/{id}/tracks` | Add tracks (`{provider, track_ids}`) |
| POST | `/api/playlists/{id}/tracks/remove` | Remove tracks (`{indices}`) |
| POST | `/api/playlists/{id}/tracks/move` | Move a track (`{from,to}`) |
| GET | `/api/local-playlists` | Daemon-local playlist summaries |
| POST | `/api/local-playlists` | Create a local playlist (`{name}`) |
| GET | `/api/local-playlists/{id}` | Local playlist metadata and tracks |
| PUT | `/api/local-playlists/{id}` | Rename a local playlist (`{name}`) |
| DELETE | `/api/local-playlists/{id}` | Delete a local playlist |
| POST | `/api/local-playlists/{id}/tracks` | Add one track (`{track}`) |
| POST | `/api/local-playlists/{id}/tracks/remove` | Remove one track (`{index}`) |
| POST | `/api/local-playlists/{id}/tracks/reorder` | Reorder one track (`{from,to}`) |
| POST | `/api/local-playlists/{id}/play` | Replace the queue and play the playlist |
| GET | `/api/local-playlists/{id}/opml` | Export a local playlist as an OPML 2.0 attachment |
| POST | `/api/local-playlists/import` | Import OPML 2.0 text (`{opml}`) as a new local playlist |
| GET | `/api/search?provider=...&q=...` | Track and playlist search |
| GET | `/api/tracks/{provider}/{track_id}` | Full track detail and description |
| GET | `/api/tracks/{provider}/{track_id}/media` | Serve one media format (`format`; supports HTTP Range) or redirect to the remote source |
| POST | `/api/tracks/{provider}/{track_id}/cache` | Queue one media format for cached playback (`format`) |
| GET | `/api/tracks/{provider}/{track_id}/stats` | File, audio, playback and history facts. URL queries and tokens are removed. |
| GET | `/api/tracks/{provider}/{track_id}/cover` | Cached cover art |
| PUT | `/api/tracks/{provider}/{track_id}/like` | Set the track like state (`{liked}`) |
| GET | `/api/queue` | Queue snapshot |
| POST | `/api/queue` | Add a track (`{track, position}`; position is `next` or `last`, default `last`; alias: `/api/queue/add`) |
| DELETE | `/api/queue` | Clear the queue |
| POST | `/api/queue/reorder` | Move an item (`{from,to}`) |
| POST | `/api/queue/remove` | Remove an item (`{index}`) |
| POST | `/api/queue/play-next` | Move an item to play next (`{index}`) |
| GET | `/api/history` | Finished plays, newest first |
| POST | `/api/play/playlist` | Replace the queue with a playlist and play (`{playlist_id, provider}`) |
| POST | `/api/play/track` | Play a track immediately |
| POST | `/api/play/format` | Switch the current track format in place (`{format_id}`) |
| POST | `/api/pause` | Pause (idempotent) |
| POST | `/api/resume` | Resume or start the current track (idempotent) |
| POST | `/api/mute` | Silence or restore daemon audio output (`{muted}`) |
| POST | `/api/next` | Next track, respecting repeat/shuffle |
| POST | `/api/previous` | Previous track, respecting repeat/shuffle |
| POST | `/api/volume` | Set volume 0–100 (clamped) |
| POST | `/api/seek` | Seek to `position_secs` |
| POST | `/api/shuffle` | Enable/disable shuffle |
| POST | `/api/repeat` | Set repeat mode (`off`, `one`, `all`) |
| POST | `/api/downloads/retry` | Retry a failed download (`{provider, track_id}`) |
| GET | `/api/cache` | Download and cover cache sizes |
| POST | `/api/cache/clean` | Delete cached files (`{scope}`) |
| GET | `/api/library/cached?provider=...` | Cached tracks for a provider |
| GET | `/api/library/cached/playlists?provider=...` | Cached playlists for a provider |
| GET | `/api/rss/feeds` | RSS feeds the daemon follows |
| POST | `/api/rss/feeds` | Add an RSS feed (`{url}`) |
| POST | `/api/rss/feeds/refresh` | Refresh every RSS feed |
| DELETE | `/api/rss/feeds/{id}` | Remove an RSS feed and its episodes |
| POST | `/api/rss/feeds/{id}/refresh` | Refresh one RSS feed |
| GET | `/api/events` | SSE snapshot and live events |
| GET | `/api/visualizer/events` | SSE spectrum frames for the full-player visualizer |

Command endpoints return the updated `Status` or `Queue` so clients can render
immediately; they do not need to wait for the matching SSE event.

### Status

```sh
curl http://127.0.0.1:8080/api/status
```

```json
{
  "name": "recvrd",
  "version": "0.9.0",
  "status": "ok",
  "uptime_seconds": 42,
  "auth": {
    "state": "ok",
    "source": null,
    "message": null
  },
  "playback": {
    "state": "stopped",
    "current": null,
    "position_secs": 0.0,
    "volume": 50,
    "repeat": "off",
    "shuffle": false
  },
  "offline": false,
  "queue_length": 0,
  "downloads": {
    "queued": 0,
    "active": 0,
    "completed": 0,
    "retrying": 0,
    "failed": 0
  },
  "providers": ["rss", "youtube"],
  "default_provider": "rss"
}
```

The `auth` field describes the default provider. When the audio sink reports
them, the response also includes optional `audio_sample_rate` and
`audio_format` fields.

### Providers

```sh
curl http://127.0.0.1:8080/api/providers
```

```json
[
  {
    "id": "rss",
    "name": "RSS",
    "default": true,
    "capabilities": {
      "search": true,
      "library": true,
      "playlists": true,
      "playlist_create": false,
      "playlist_edit": false,
      "track_like": false,
      "downloads": true,
      "covers": true
    },
    "auth": {
      "state": "ok",
      "source": null,
      "message": null
    },
    "playback": "download",
    "playback_modes": ["download", "stream", "stream_then_download"]
  }
]
```

`GET /api/providers` lists every configured provider. Each entry names the
provider, marks the default, lists the actions it supports, reports its auth
state and its playback mode. Clients hide actions a provider does not support.
RSS needs no auth, so its auth state is always `ok` with no source. The
Podverse provider is omitted until `podverse.base_url` or
`RECVRD_PODVERSE_URL` is set. The TIDAL provider is omitted until
`tidal.client_id` and `tidal.client_secret` are set. Its auth state is
`missing` before login. It never defaults to `ok`.

### Playback modes

A provider plays in one of three modes:

- `download` — wait for the cache download, then play the file.
- `stream` — play the remote source without keeping a cache.
- `stream_then_download` — play the remote source and download the cache in
  the background.

The defaults are `download` for YouTube and RSS and `stream_then_download` for
Podverse. YouTube supports only `download`. RSS and Podverse support all three.
TIDAL supports only `stream`. A `download` or `stream_then_download` request
for TIDAL returns 400.
A provider without a remote source falls back to a download in `download` and
`stream_then_download` modes. In `stream` mode, the track fails with an error.

```sh
curl -X PUT http://127.0.0.1:8080/api/providers/rss/playback \
  -H 'content-type: application/json' \
  -d '{"mode": "stream"}'
```

The response is the updated `ProviderInfo`. An unsupported mode returns 400;
an unknown or unconfigured provider returns 404. The choice is saved in
`$XDG_CONFIG_HOME/recvrd/settings.toml`. The daemon owns that file: it is
written atomically and replaced by defaults when it cannot be parsed. Keep
user-managed settings in `config.toml`.

`playback.source_kind` in `Status` is `file` or `stream` while a track plays.
It is omitted when nothing is loaded.

### Offline mode

Offline mode is a manual switch. The daemon does not probe connectivity.
While it is on, the daemon makes no network provider calls:

- library and playlist requests return cached playlists only
- search matches cached tracks and playlists locally
- track detail returns a cached track only
- queue playback skips uncached tracks
- cover art uses cached files only
- playback mode and cache state stay local
- the Local files provider keeps its normal library, playlist, search,
  track detail and playback routes

```sh
curl http://127.0.0.1:8080/api/offline
curl -X PUT http://127.0.0.1:8080/api/offline \
  -H 'content-type: application/json' \
  -d '{"enabled": true}'
```

`PUT /api/offline` returns the updated `Status`. Enabling it cancels
in-flight downloads and resets their queue status. The switch is saved in
`settings.toml` and survives a daemon restart. A restart in offline mode
does not refresh RSS feeds, queue restored downloads, or create the YouTube
client. Turning the switch off creates the client without restarting the
daemon.

An action that needs a network provider, or an uncached track, returns 409
`offline_unavailable`. A cached track plays normally through
`/api/play/track`. Cached list responses carry `"cached": true` on each
track.

Library and search requests take an optional `provider` parameter. A missing
value means the default provider. Providers are ordered Local files, RSS,
Podverse, YouTube Music, then TIDAL. The default is the first configured
provider. Local files need a music directory. Podverse needs a base URL.
TIDAL needs user credentials. RSS is always available. An unknown name returns 400 with
`unknown provider {name}`. Upstream errors name the provider, for example
`youtube: search failed: ...`.

```sh
curl 'http://127.0.0.1:8080/api/playlists?provider=youtube'
curl 'http://127.0.0.1:8080/api/search?provider=youtube&q=civilization'
```

### RSS feeds

The RSS provider follows RSS 2.0 and Atom feeds. A feed is a playlist and
its episodes are tracks, so feeds work through the library, search, queue
and playback endpoints with `provider=rss`. Feed URLs persist in
`rss-feeds.json` in the data directory. A feed refresh uses a conditional
GET (ETag and Last-Modified) and never duplicates episodes: an episode
keeps its track ID across refreshes.

```sh
curl http://127.0.0.1:8080/api/rss/feeds
curl -X POST http://127.0.0.1:8080/api/rss/feeds \
  -H 'content-type: application/json' \
  -d '{"url": "https://example.com/feed.xml"}'
curl -X POST http://127.0.0.1:8080/api/rss/feeds/0123456789abcdef/refresh
curl -X DELETE http://127.0.0.1:8080/api/rss/feeds/0123456789abcdef
```

An added feed returns 201 with the feed, including its episode count:

```json
{
  "id": "0123456789abcdef",
  "url": "https://example.com/feed.xml",
  "title": "Test Tones",
  "episode_count": 2,
  "last_fetched": 1763400000
}
```

A bad feed URL returns 400. A feed that cannot be fetched or parsed
returns 502. An unknown feed ID returns 404 on refresh and remove.

### Podverse

Set `podverse.base_url` in `config.toml` or `RECVRD_PODVERSE_URL` to enable
the provider. The library lists recently updated music channels. Search
returns music channels as playlists. Open a channel to list its items.

```sh
curl 'http://127.0.0.1:8080/api/search?provider=podverse&q=lofi'
curl 'http://127.0.0.1:8080/api/playlists/LJ24O9e4mv?provider=podverse'
curl http://127.0.0.1:8080/api/tracks/podverse/YvIRJrjZVe
```

A Podverse track carries a media source and provider metadata:

```json
{
  "provider": "podverse",
  "track_id": "YvIRJrjZVe",
  "title": "New Year",
  "artist": "Jon Ross",
  "album": "Rock The Halls",
  "duration": "4:03",
  "source": {
    "url": "https://cdn.example/track.mp3",
    "mime": "audio/mpeg",
    "length": 5845483,
    "seekable": true,
    "kind": "audio"
  },
  "metadata": {
    "image_url": "https://cdn.example/cover.jpg",
    "published_at": "2026-11-10T18:49:40.000Z",
    "channel_id": "2984",
    "channel_title": "Rock The Halls",
    "feed_url": "https://wavlake.com/feed/music/1",
    "website_url": "https://www.wavlake.com/album/1",
    "season_number": 1,
    "year": 2026
  }
}
```

The detail route returns the same track in a `track` object and the full item
description in `description`. Podverse plays in `stream_then_download` by
default; see [Playback modes](#playback-modes). Podverse channels are
read-only.

### Media formats

A track has a `source` object by default. When a provider finds more than one
playable format, the track also has a `formats` array. The `source` object is
the active format. Each format has a stable `id`, a `label`, a `source`,
optional `bitrate`, `height` and `codecs` fields, and a media `kind`.

RSS feeds can list extra media with `podcast:alternateEnclosure` and
`podcast:source`. Podverse items can list several enclosures and enclosure
sources. For example, a Jupiter Broadcasting episode exposes an audio format
and a video format:

```json
"formats": [
  {
    "id": "audio",
    "label": "Audio (MP3)",
    "source": {
      "url": "https://cdn.example/episode.mp3",
      "mime": "audio/mpeg",
      "length": 71957866,
      "seekable": true,
      "kind": "audio"
    }
  },
  {
    "id": "video-1080p",
    "label": "Full HD Video",
    "source": {
      "url": "https://cdn.example/episode.mp4",
      "mime": "video/mp4",
      "length": 2102591628,
      "seekable": true,
      "kind": "video"
    },
    "bitrate": 2190000,
    "height": 1080,
    "codecs": "avc1.640028,mp4a.40.2"
  }
]
```

`GET /api/tracks/{provider}/{track_id}/media` returns media bytes for a
format. Pass the format ID in `format`. Without `format`, the route uses the
active `source`. A cached file is served with HTTP Range support. A remote
format returns a `302` redirect to its source. An unknown format returns
`400`. In offline mode, an uncached format returns `409` with code
`offline_unavailable`.

`POST /api/tracks/{provider}/{track_id}/cache` queues the selected format for
the download cache. Pass the format ID in `format`. The route returns
`{"ok":true}`. In offline mode, an uncached format returns `409` with code
`offline_unavailable`. Local files and TIDAL tracks return `400`.

`POST /api/play/format` switches the current track to one of its formats in
place. Pass the format ID in `format_id`. The daemon keeps the queue and
current index. Optional `position_secs` sets the position after the switch.
Optional `play` sets the play state. Omit both to keep the current position
and play state. `play: false` switches the source and pauses the daemon at the
position for client video playback. An unknown format returns `400`. In
offline mode, an uncached format returns `409` with code
`offline_unavailable`.

`POST /api/play/track` accepts optional `play: false` to make a track current
and paused at the start for client video playback.

Audio formats use the daemon audio path. The web UI renders video formats in a
video element. For tracks with a separate audio format, the video picture
plays muted while the daemon keeps playing the audio format on the same clock.
Video-only tracks play the video element's audio. `POST /api/mute` can silence
or restore the daemon output without changing the logical volume. The same
format model serves live TV and DVR files.

A playlist response can carry `links` when another configured provider has the
same feed. The daemon matches normalized feed URLs. The match ignores URL
userinfo, host casing, default ports and fragments. The linked provider keeps
its own downloads, positions and history.

```json
{
  "id": "wkSuf56usI",
  "name": "HeyCitizen's Lo-Fi Hip-Hop Beats to Study and Relax to",
  "feed_url": "https://files.heycitizen.xyz/Songs/Albums/Lofi-Experience/lofi.xml",
  "links": [
    {
      "provider": "rss",
      "id": "0123456789abcdef",
      "name": "HeyCitizen"
    }
  ]
}
```

#### Podverse position sync

Set `podverse.sync = true` in `config.toml` or `RECVRD_PODVERSE_SYNC=true`
to sync per-track positions with the Podverse queue. Sync also needs a
token (`podverse.token` or `RECVRD_PODVERSE_TOKEN`) and a signed-in
account with an unexpired membership. The default is off.

Local storage stays the source of truth. Sync works only for Podverse
and RSS tracks. YouTube tracks never sync. Sync writes the position
on pause, seek, and stop, moves a finished track to history, and
reads the remote position when a track starts. It never blocks
playback. A failed sync leaves local state alone.

The daemon selects the active account queue. It never creates a
queue. Podverse tracks sync by item ID. RSS tracks sync by feed URL
and enclosure URL. A 401 or 403 stops sync for the rest of the run.
A 429 pauses sync until the server allows it again.

Conflict policy: the newer write wins. The daemon adopts the remote
position only when the remote write is newer than the last local
write for the track, with a 5 second tolerance for clock skew. When
the remote row has no write time, the daemon adopts it only when the
local map has no entry for the track. A remote position at the end of
a track clears the local entry. A local rewind to zero clears the
local entry and the remote position stays, because the server keeps
the maximum position. The daemon never switches tracks from a remote
read.

The deployed API version is unconfirmed. The client uses the paths
and bodies from the public Podverse API source. The live OpenAPI
document was not readable from this machine. Verify the paths
against a release before you trust the sync on a new instance.

### TIDAL

Set `tidal.client_id` and `tidal.client_secret` in `config.toml` to enable
the provider. The environment names are `RECVRD_TIDAL_CLIENT_ID`,
`RECVRD_TIDAL_CLIENT_SECRET` and `RECVRD_TIDAL_QUALITY`. Recvrd ships no
default pair. Quality accepts `LOW`, `HIGH` and `LOSSLESS`. The default is
`LOSSLESS`. TIDAL can serve a lower tier than requested. The daemon logs
the served tier and plays the returned manifest.

The device login endpoint accepts only a limited-input-device client. A
TIDAL developer portal app is not a limited-input-device client. Its pair
fails at login.

The provider uses the unofficial TIDAL v1 API. The official developer
platform allows playback only through the official player SDK. A developer
portal pair may read the catalog and still fail at playback.

Log in with the device flow:

```sh
curl -X POST http://127.0.0.1:8080/api/providers/tidal/login
curl http://127.0.0.1:8080/api/providers/tidal/login
curl -X DELETE http://127.0.0.1:8080/api/providers/tidal/login
```

The start response carries `state`, `verification_url`, `user_code` and
`expires_in_secs` while the login is pending. Open the link and enter the
code. The daemon polls TIDAL and saves the session. Poll the status route
until the state is `logged_in`. The web UI shows the same link and code.
Offline mode refuses a login start with 409. An unconfigured provider
returns 404.

```sh
curl 'http://127.0.0.1:8080/api/search?provider=tidal&q=lofi'
curl 'http://127.0.0.1:8080/api/playlists?provider=tidal'
curl 'http://127.0.0.1:8080/api/playlists/favorites?provider=tidal'
curl 'http://127.0.0.1:8080/api/playlists/album:12345?provider=tidal'
curl http://127.0.0.1:8080/api/tracks/tidal/12345
curl -X PUT http://127.0.0.1:8080/api/tracks/tidal/12345/like \
  -H 'content-type: application/json' -d '{"liked": true}'
```

Search returns tracks, albums and playlists. Albums appear as playlist
entries with an `album:` ID prefix. The library lists favorite tracks
first, then the user playlists. TIDAL playlists are read-only. A like
adds or removes a favorite track. Local daemon playlists can hold TIDAL
tracks.

A TIDAL track carries no `source`. Stream URLs expire. The daemon
resolves a fresh URL at play time. TIDAL audio streams only. It never
enters the download cache, and it does not play in offline mode.

### Library and search

```sh
curl http://127.0.0.1:8080/api/playlists
curl http://127.0.0.1:8080/api/playlists/VLPL123
curl 'http://127.0.0.1:8080/api/search?q=civilization'
```

`GET /api/playlists/{id}` returns:

```json
{
  "playlist": {
    "id": "VLPL123",
    "name": "Focus",
    "subtitle": "YouTube Music"
  },
  "tracks": [
    {
      "provider": "youtube",
      "track_id": "abcdefghijk",
      "title": "Song",
      "artist": "Artist",
      "album": "Album",
      "duration": "3:24"
    }
  ]
}
```

Search returns `{ "tracks": [...], "playlists": [...] }`. An empty `q` is
rejected with 400. Upstream failures return 502 with an actionable message.

Each track in a playlist detail, search, or track detail response carries
a `cached` flag. The flag is true when a non-empty audio file exists for
the track in the download cache. The field is omitted when false. Clients
use the flag to show a track as cached or unavailable without a check per
track. The queue does not carry the flag.

### Cover art

```sh
curl -o cover.jpg http://127.0.0.1:8080/api/tracks/youtube/abcdefghijk/cover
```

The endpoint supports every provider. The daemon returns the image bytes with
the content type detected from their magic bytes (`image/png`, `image/jpeg`,
`image/webp`, `image/gif`, or `application/octet-stream`),
`Cache-Control: public, max-age=604800, immutable` and an `ETag`. A request
with a matching `If-None-Match` header returns 304.

The daemon stores the image in
`$XDG_CACHE_HOME/recvrd/covers/<provider>/<track_id>.jpg` regardless of the
actual image format. YouTube tries `maxresdefault.jpg` first and falls back to
`hqdefault.jpg`. RSS and Podverse fetch the image URL from their metadata.
Local files use the embedded tag cover, then a sidecar cover. TIDAL fetches
the album cover. An invalid track ID or a failed fetch returns 404 with the
normal error envelope. While offline, an uncached remote cover returns 409
`offline_unavailable`; Local covers stay available.

Set `cover_cache_mb` in `config.toml` to limit the cache size. The default is
100 MiB. A value of 0 disables the limit. This endpoint does not change the
JSON `Track` shape.

### Track likes

```sh
curl -X PUT http://127.0.0.1:8080/api/tracks/youtube/abcdefghijk/like \
  -H 'Content-Type: application/json' -d '{"liked":true}'
```

`PUT /api/tracks/{provider}/{track_id}/like` sets the like state of one
YouTube Music or TIDAL track. A `liked` value of true adds a YouTube Music
track to Liked Music or adds a TIDAL track to favorites. A false value removes
it. The call needs a provider session. The endpoint returns 401 when the
session expired. Other providers return 400 because they do not support
likes, and offline mode returns 409. The response is `{"ok":true}`.

A track object carries a `liked` field when the provider reports the
state. The field is omitted when the provider has no state. The web UI
shows a liked marker on those tracks.

### Cache

```sh
curl http://127.0.0.1:8080/api/cache
curl -X POST http://127.0.0.1:8080/api/cache/clean \
  -H 'content-type: application/json' -d '{"scope": "all"}'
```

`GET /api/cache` reports the sizes of the download and cover caches from
disk, in bytes and files. `POST /api/cache/clean` deletes cached files for
one scope: `downloads`, `covers`, or `all` (the default). The response
reports the freed bytes and deleted file counts per scope.

Cleaning downloads stops active downloads first, then deletes the files and
resets the queue download statuses to not downloaded. Playlists, the queue,
the playback state, and the settings are kept. The file of the current track
is kept. When that file is missing and the provider uses a download mode
(not `stream`, TIDAL or Local files), the daemon queues the current track
again so a download in progress resumes and the current track keeps playing.

The download cache has a size limit from `cache_limit_mb` in `config.toml`
(default 10240 MiB, 0 disables). When the cache exceeds it, the daemon evicts
the oldest complete download pairs (audio plus sidecar) until it is back under
the limit. Only the current track is kept. Queued tracks can be evicted and
their download status resets to `not_downloaded`. `.part` files and incomplete
downloads are never evicted, so an active download is safe. Stopping downloads
removes their `.part` files.

The headless command does the same clean:

```sh
recvrd cache clean --scope downloads
```

When the daemon answers, the command uses the API. When the daemon does not
answer, the command cleans the files directly from disk and keeps the
current track from the saved playback state. Active downloads are not
stopped in that case, so stop the daemon first for a full clean.

### History

```sh
curl http://127.0.0.1:8080/api/history
```

`GET /api/history` lists finished plays, newest first. The daemon records
a play when a track plays for 30 seconds or more. Each entry names the
provider, track, title, artist, album, duration, start time as Unix seconds,
seconds played, and whether the track played to the end. A play that ends
early still appears, with `completed` false. The daemon keeps the last 1000
plays or 90 days in `history.jsonl` in the state directory, and the list
survives a daemon restart.

### Cached library

```sh
curl 'http://127.0.0.1:8080/api/library/cached?provider=podverse'
curl 'http://127.0.0.1:8080/api/library/cached/playlists?provider=podverse'
```

`GET /api/library/cached` lists the complete downloads for one provider.
The daemon reads the metadata sidecars below `downloads/<provider>/` and
returns the tracks whose audio file exists and is not empty. The endpoint
makes no provider call, so it works with no network. A track that is still
downloading, or whose sidecar does not parse, is not listed. TIDAL never
downloads, so its cached list is always empty.

`GET /api/library/cached/playlists` groups the same tracks into playlists
by channel. A track joins the playlist of its channel ID when it has one,
otherwise the playlist of its album. A track with neither a channel nor an
album appears in the track list but in no playlist. Each playlist carries
its tracks, so one call returns the full cached library for the provider.

A track from the cached list plays through `POST /api/play/track`, like any
other track. The daemon plays the cached file.

### Playlist edits

Playlist IDs are opaque provider-specific strings. Use the ID returned by the
library or search. The edit routes accept 1 to 128 ASCII letters, digits, `-`
or `_`; YouTube browse IDs commonly start with `VL`.

```sh
# Create a playlist. The response is 201 with the new Playlist.
curl -X POST http://127.0.0.1:8080/api/playlists \
  -H 'content-type: application/json' \
  -d '{"title":"Mix","description":"","privacy":"private"}'

# Rename a playlist. The response is the updated Playlist.
curl -X PATCH http://127.0.0.1:8080/api/playlists/VLPL123 \
  -H 'content-type: application/json' \
  -d '{"title":"New name"}'

# Delete a playlist. The response is {"ok":true}.
curl -X DELETE http://127.0.0.1:8080/api/playlists/VLPL123

# Add tracks. The response is the updated track list.
curl -X POST http://127.0.0.1:8080/api/playlists/VLPL123/tracks \
  -H 'content-type: application/json' \
  -d '{"provider":"youtube","track_ids":["abcdefghijk"]}'

# Remove tracks by index. The response is the updated track list.
curl -X POST http://127.0.0.1:8080/api/playlists/VLPL123/tracks/remove \
  -H 'content-type: application/json' \
  -d '{"indices":[0]}'

# Move a track. The response is the updated track list.
curl -X POST http://127.0.0.1:8080/api/playlists/VLPL123/tracks/move \
  -H 'content-type: application/json' \
  -d '{"from":0,"to":1}'
```

The daemon validates these values before it sends an upstream request:

- The title has 1 to 150 characters. It cannot contain `<`, `>` or control
  characters.
- The description has 5000 characters or fewer.
- Each track ID has 11 characters from `A-Z`, `a-z`, `0-9`, `-` and `_`.
- Playlist edits run through YouTube Music, so `provider` must be `youtube`.
- One request adds or removes 100 tracks or fewer.
- Indices and track IDs are unique in one request.

An out-of-range track index or move position returns 400. An expired session
returns 401 with code `auth_expired` and a message that says to refresh
`headers.txt` and restart the daemon.

The YouTube provider sends the edits to the authenticated `playlist/create`,
`browse/edit_playlist` and `playlist/delete` endpoints. Removal and reordering
need each item's `setVideoId`. The daemon fetches the playlist before each edit.

### Local playlists

The daemon stores local playlists in `playlists.json` in its state directory.
A local playlist can hold tracks from any provider. It does not need a
provider account.

`GET /api/local-playlists` returns summaries. `POST /api/local-playlists`
creates one. `PUT /api/local-playlists/{id}` renames it. `DELETE` removes it.
The create and rename body is `{"name":"Mix"}`.

`GET /api/local-playlists/{id}` returns the playlist and its tracks. The
daemon recomputes each `cached` flag from disk; a Local files track counts as
cached only when its source file exists and is not empty. `POST .../tracks`
adds one full track DTO. `POST .../tracks/remove` removes one index. `POST
.../tracks/reorder` moves one index. Duplicate tracks are allowed.

Names are trimmed and limited to 150 characters. An unknown playlist returns
404. An invalid name or index returns 400.

`POST /api/local-playlists/{id}/play` replaces the queue with the playlist.
The daemon starts the first playable track. Each track uses its provider
playback mode. The daemon skips a track from an unconfigured provider or a
missing local file. It logs a warning for each skipped track. In offline mode,
it also skips uncached remote tracks. The route returns 400 when no track can
play.

`GET /api/local-playlists/{id}/opml` returns an OPML 2.0 document as an
`application/xml` attachment. The head carries the playlist title, one
`<outline>` names the playlist, and each track is a child outline with
`type="track"`, `text`, `provider`, `trackId`, `artist`, `album`, `duration`,
and either a redacted remote `url` or a local `path`. Remote URL credentials,
queries and fragments are stripped. Local tracks carry `path` and `trackId`.

`POST /api/local-playlists/import` takes `{"opml":"..."}` and returns 201 with
`{"playlist": PlaylistDetail, "imported": number, "skipped": [...]}`. Each
skipped entry reports `title`, `provider`, `track_id` and `reason`. Import
matches entries by provider and track ID; local entries also require an
existing path. Unknown providers, invalid track IDs and missing local files
are skipped and reported. Documents with a DTD, an entity declaration or a
size over 2 MiB are rejected with 400. The playlist title comes from the OPML
`<title>`, falling back to `Imported playlist`.

```sh
# Create a local playlist. The response is 201 with the new Playlist.
curl -X POST http://127.0.0.1:8080/api/local-playlists \
  -H 'content-type: application/json' \
  -d '{"name":"Mix"}'

# Add one track. The response is the updated PlaylistDetail.
curl -X POST http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef/tracks \
  -H 'content-type: application/json' \
  -d '{"track":{"provider":"podverse","track_id":"YvIRJrjZVe","title":"Episode","artist":"Host","album":"Show","duration":"3:00"}}'

# Remove one track by index.
curl -X POST http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef/tracks/remove \
  -H 'content-type: application/json' \
  -d '{"index":0}'

# Reorder one track.
curl -X POST http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef/tracks/reorder \
  -H 'content-type: application/json' \
  -d '{"from":0,"to":1}'

# Play the playlist. The response is the updated Status.
curl -X POST http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef/play

# Rename and delete.
curl -X PUT http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef \
  -H 'content-type: application/json' \
  -d '{"name":"Road trip"}'
curl -X DELETE http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef

# Export and import OPML.
curl -OJ http://127.0.0.1:8080/api/local-playlists/0123456789abcdef0123456789abcdef/opml
curl -X POST http://127.0.0.1:8080/api/local-playlists/import \
  -H 'content-type: application/json' \
  --data-binary "$(jq -Rs '{opml: .}' mix.opml)"
```

### Playback and queue

```sh
# Replace the queue and start playing
curl -X POST http://127.0.0.1:8080/api/play/playlist \
  -H 'content-type: application/json' \
  -d '{"playlist_id":"VLPL123"}'

# Play one track now
curl -X POST http://127.0.0.1:8080/api/play/track \
  -H 'content-type: application/json' \
  -d '{"track":{"provider":"youtube","track_id":"abcdefghijk","title":"Song","artist":"Artist","album":"Album","duration":"3:24"}}'

# Queue management
curl http://127.0.0.1:8080/api/queue
curl -X POST http://127.0.0.1:8080/api/queue \
  -H 'content-type: application/json' \
  -d '{"track":{"provider":"youtube","track_id":"abcdefghijk","title":"Song","artist":"Artist","album":"Album","duration":"3:24"}}'
curl -X POST http://127.0.0.1:8080/api/queue \
  -H 'content-type: application/json' \
  -d '{"track":{"provider":"youtube","track_id":"abcdefghijk","title":"Song","artist":"Artist","album":"Album","duration":"3:24"},"position":"next"}'
curl -X POST http://127.0.0.1:8080/api/queue/play-next \
  -H 'content-type: application/json' -d '{"index":4}'
curl -X POST http://127.0.0.1:8080/api/queue/reorder \
  -H 'content-type: application/json' -d '{"from":0,"to":2}'
curl -X POST http://127.0.0.1:8080/api/queue/remove \
  -H 'content-type: application/json' -d '{"index":1}'
curl -X DELETE http://127.0.0.1:8080/api/queue

# Transport and modes
curl -X POST http://127.0.0.1:8080/api/pause
curl -X POST http://127.0.0.1:8080/api/resume
curl -X POST http://127.0.0.1:8080/api/next
curl -X POST http://127.0.0.1:8080/api/previous
curl -X POST http://127.0.0.1:8080/api/volume \
  -H 'content-type: application/json' -d '{"volume":75}'
curl -X POST http://127.0.0.1:8080/api/seek \
  -H 'content-type: application/json' -d '{"position_secs":42.5}'
curl -X POST http://127.0.0.1:8080/api/shuffle \
  -H 'content-type: application/json' -d '{"enabled":true}'
curl -X POST http://127.0.0.1:8080/api/repeat \
  -H 'content-type: application/json' -d '{"repeat":"all"}'

# Retry a failed download
curl -X POST http://127.0.0.1:8080/api/downloads/retry \
  -H 'content-type: application/json' -d '{"provider":"youtube","track_id":"abcdefghijk"}'
```

Queue snapshots look like:

```json
{
  "items": [
    {
      "track": {
        "provider": "youtube",
        "track_id": "abcdefghijk",
        "title": "Song",
        "artist": "Artist",
        "album": "Album",
        "duration": "3:24"
      },
      "download": { "state": "not_downloaded" }
    }
  ],
  "current": 0,
  "repeat": "off",
  "shuffle": false
}
```

Invalid indices, negative seek positions and empty searches return 400. Volume
values above 100 are clamped to 100. Pause does nothing when the daemon is
stopped. Resume starts the current track when the daemon is stopped, at the
saved position when the daemon restored one. Switching tracks saves the
position of each track. Starting a track again resumes that position.

In `download` mode, playing a playlist or track and enqueueing a track queue
audio for download for providers that support downloads (YouTube Music, RSS
and Podverse), except while offline mode is on. `stream` mode, TIDAL and Local
files never queue downloads. If the file is not cached yet, the track stays
selected but playback waits for the `download` event with
`state: "downloaded"`; it then starts automatically. The same lazy queueing
happens in `stream_then_download` mode when the stream cannot be opened and
playback falls back to the cache, and whenever playback needs a download for
the current track. A failed download for the current track emits an `error`
event and moves to the next track; failures are also exposed as the `failed`
count in `/api/status`. `POST /api/downloads/retry` returns `202` for a track
the daemon has seen, or `404` for an unknown track ID.

## SSE: `GET /api/events`

```sh
curl -N http://127.0.0.1:8080/api/events
```

The response is `text/event-stream` with `Cache-Control: no-cache` and
`X-Accel-Buffering: no`. A fresh connection receives a named `snapshot` event
followed by incremental events:

```
event: snapshot
id: 0
data: {"id":0,"event":{"type":"snapshot","status":{...},"queue":{...}}}

id: 1
data: {"id":1,"event":{"type":"playback","playback":{...}}}

id: 2
data: {"id":2,"event":{"type":"queue","queue":{...}}}
```

Event kinds (`EventKind` in the bindings):

| `type` | Payload |
| --- | --- |
| `snapshot` | Full `Status` and `Queue` on connect |
| `playback` | Playback snapshot (state, position, volume, modes) |
| `queue` | Full queue snapshot |
| `download` | `provider`, `track_id` and download status |
| `track_ended` | `provider` and `track_id` of the finished track |
| `error` | `ApiError` object (`code` and `message`) |
| `offline` | `enabled` after the manual switch changes |
| `library_changed` | Library needs refreshing |

The daemon also sends a named `heartbeat` event every 15 seconds:

```
event: heartbeat
data: {}
```

The heartbeat carries no id. It does not change `Last-Event-ID` and does not
change replay.

### Reconnect and replay

Event ids are monotonically increasing. The daemon retains the last 256 events.
To resume, send the last seen id in the standard `Last-Event-ID` header or the
`last_event_id` query parameter:

```sh
curl -N -H 'Last-Event-ID: 2' http://127.0.0.1:8080/api/events
curl -N 'http://127.0.0.1:8080/api/events?last_event_id=2'
```

- If the requested id is still in the replay window, the daemon replays only
  newer events and does not resend the snapshot.
- If the id is unknown, older than the window, or from the future, the daemon
  sends a fresh `snapshot` (with the current newest id) so the client can
  resynchronise.
- If a client cannot keep up, the daemon drops the oldest events for that
  connection and logs a warning. The daemon then sends a fresh `snapshot` with
  the newest id, so the client resynchronises without a reconnect.

## Visualizer: `GET /api/visualizer/events`

This endpoint streams 64 spectrum bands at about 30 frames per second:

```sh
curl -N http://127.0.0.1:8080/api/visualizer/events
```

Each frame uses `event: visualizer` and this JSON body, with 64 band values
from 0 to 255 and a peak value:

```json
{"bands":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,12,120],"peak":120}
```

The endpoint needs a PipeWire output. It returns `404` on other platforms and
before the output starts. The daemon does no spectrum work while no client
listens. The visualizer stream sends only `visualizer` frames; it has no
separate heartbeat event. Frames stop arriving when the output is unavailable.

## TypeScript and other clients

Build the bindings with:

```sh
cargo test -p recvrd-api
```

The generated files in `crates/recvrd-api/bindings/` are checked by CI for
drift. The web UI and MCP proxy consume these DTOs; see
[docs/architecture.md](architecture.md).
