# Stillframe

Digital signage server for Apple TV players. This README covers deployment and troubleshooting only.

Status: early access. The server serves TLS with a self-signed certificate on the same port as plain HTTP (see [TLS](#tls)); for anything beyond a trusted LAN, put it behind a TLS reverse proxy. The Apple TV player and Studio editor apps live in a separate repository.

## Run

```sh
STILLFRAME_DATA_DIR=./data nix run .#server
```

On first start without OIDC, a bootstrap admin token is written to `<data dir>/bootstrap-token` (mode 0600); the log prints its path, never the token.

## Configuration

Environment variables (or a TOML file via `STILLFRAME_CONFIG` using the same keys in lowercase):

| Variable | Default | Notes |
|---|---|---|
| `STILLFRAME_PORT` | 8420 | |
| `STILLFRAME_BIND` | 0.0.0.0 | |
| `STILLFRAME_DATA_DIR` | ./data | `db.sqlite`, `backups/`, `tmp/`, `tls/` |
| `STILLFRAME_TLS` | auto | `auto` or `off`; TCP listener only (see [TLS](#tls)) |
| `STILLFRAME_TLS_CERT_FILE` | | your own PEM certificate chain; set together with the key file |
| `STILLFRAME_TLS_KEY_FILE` | | your own PEM private key |
| `STILLFRAME_BOOTSTRAP_TOKEN_FILE` | | static org-admin bearer token |
| `STILLFRAME_OIDC_ISSUER` | | enables OIDC sign-in |
| `STILLFRAME_OIDC_CLIENT_ID` | | set this or the audience: with OIDC on, the server refuses to start without one |
| `STILLFRAME_OIDC_AUDIENCE` | client id | expected `aud`; tokens the issuer signed for other applications are refused |
| `STILLFRAME_OIDC_GROUPS_CLAIM` | groups | |
| `STILLFRAME_OIDC_ADMIN_GROUPS` | | comma list, grants org admin |
| `STILLFRAME_OIDC_EDITOR_GROUPS` | | comma list, grants org editor |
| `STILLFRAME_OIDC_TOKEN_TYPE` | access_token | or `id_token` |
| `STILLFRAME_BONJOUR` | true | mDNS advertisement |
| `STILLFRAME_ORG_NAME` | | organization name shown in the apps and on paired TVs; if unset, set it in Studio's first-run setup |
| `STILLFRAME_ORG_TIMEZONE` | host zone, else UTC | IANA zone for every schedule; if unset, Studio can set it. `STILLFRAME_TIMEZONE` is refused at startup |
| `STILLFRAME_METRICS_LISTEN` | | a second listener serving only `/metrics`, without sign-in (see [Metrics](#metrics)) |
| `STILLFRAME_TELEMETRY` | false | send the daily anonymous report (see [What a server reports](#what-a-server-reports)) |
| `STILLFRAME_TELEMETRY_URL` | `https://telemetry.stillfra.me/v1/report` | where it goes |
| `STILLFRAME_UPDATE_CHECK_URL` | `https://downloads.stillfra.me/mac/latest.json` | where the newest app release is read; `off` never asks (see [App updates](#app-updates)) |
| `STILLFRAME_MIN_APP_VERSION_MACOS`, `_IOS`, `_TVOS` | | raise the oldest app version that platform may run |
| `STILLFRAME_LISTEN` | | `unix:/path/to.sock` listens on a unix socket instead of `BIND`:`PORT` (no Bonjour) |
| `STILLFRAME_PUBLIC_URL` | | externally reachable base URL when behind a reverse proxy; reported in `/v1/info`. Setting it turns on the pairing claim link and QR code on the TV (see Pairing and the TV menus) |
| `STILLFRAME_S3_ENDPOINT` | | file storage (any S3-compatible store); with any `S3_*` set, endpoint, bucket, key id and secret are all required |
| `STILLFRAME_S3_BUCKET` | | |
| `STILLFRAME_S3_ACCESS_KEY_ID` | | |
| `STILLFRAME_S3_SECRET_ACCESS_KEY_FILE` | | or `STILLFRAME_S3_SECRET_ACCESS_KEY` |
| `STILLFRAME_S3_REGION` | auto | |
| `STILLFRAME_S3_PREFIX` | | key prefix for every file |
| `STILLFRAME_S3_PATH_STYLE` | true | |
| `STILLFRAME_TRUST_FORWARDED_FOR` | false | believe the last `X-Forwarded-For` hop as the client address: shown to whoever approves a sign-in code, and used for per-address limits on unauthenticated codes. Turn on only behind a proxy you control that sets it |
| `STILLFRAME_LISTEN_MODE` | 666 | octal permission bits of the unix socket; use 660 with a shared group to restrict who can connect |
| `STILLFRAME_UNKNOWN_GROUPS` | trust | what a person's roles are when the server has never seen their sign-in groups (they made a key or an invitation before groups were kept and haven't signed in since). `trust`: their keys and invitations keep the rights they were made with, and the server logs at startup the keys older than 30 days that rely on this. `empty`: no org role, no monitor role, and space roles only from their own space membership rows. Hosted runs `empty` |
| `STILLFRAME_RECONCILE_BUCKET` | false | turn on the daily job that moves objects nothing in the database owns to `.stillframe/trash/` (see below) |

At the identity provider, register `stillframe-server://oauth/callback` as a redirect URI of the app's public (PKCE) client. The apps use it to sign in to any self-hosted server.

The server is one organization. Its name and timezone come from the env vars above when set (then Studio shows them as read-only), otherwise from first-run setup in Studio (`PATCH /v1/settings`, org admin).

**Bucket reconciliation** (`STILLFRAME_RECONCILE_BUCKET=true`) compares `spaces/` and `.stillframe/blobs/` under the storage prefix with the database once a day and cleans up what a lost race left behind. It is careful by design:

- It writes `.stillframe/owner.json` (this server's id and a database epoch) on its first run and does nothing else that run. A marker naming another server, or an older or newer epoch (the database was restored, or two servers share the prefix), stops every later run. If this database really is the current one and alone on the prefix, delete the marker; the next run writes a new one.
- Only objects last written more than a day ago, and before the newest row in the database, are considered. Keys are compared after percent-decoding and Unicode NFC.
- If more than 50 objects, or more than 5% of those listed, look unowned, the run stops without touching anything.
- Nothing is deleted outright: each object is copied to `.stillframe/trash/<its key>` and then removed, and trash older than 14 days is deleted by a later run. Objects over 5 GiB are left in place and logged.

### TLS

With `STILLFRAME_TLS=auto` the one TCP port answers both HTTPS and plain HTTP, so saved `http://` addresses keep working. On first start the server makes an ECDSA key, `<data dir>/tls/key.pem` (mode 0600, folder 0700), and a self-signed certificate, `cert.pem`. The certificate is re-issued from the same key at startup when it is missing, unreadable or within 30 days of expiry. The server refuses to start if `key.pem` is readable by others or damaged.

Clients trust the **key pin**: the SHA-256 (lowercase hex) of the certificate's SubjectPublicKeyInfo. It is logged at startup, reported as `tls_pin` in `/v1/info` and advertised over Bonjour. It changes only if the key does: keep `tls/` when you move the server. With your own certificate files the pin follows your key.

`STILLFRAME_TLS=off` serves plain HTTP only. A unix socket (`STILLFRAME_LISTEN`) never uses TLS.

### Pairing and the TV menus

A new TV shows a six character code (no `0 O 1 I L Q`; shown as `H7K 4PW`, typed in any case, with or without the space or a dash). When `STILLFRAME_PUBLIC_URL` is set, the pairing response also carries a claim link, `<public url>/claim?code=<CODE>`, which the TV draws as a QR code. Scanning it opens a small page on the server (`GET /claim`, no sign-in, no external requests) that shows the code and tries to open Stillframe Studio through `stillframe://claim?code=<CODE>`. A self-hosted server without a public URL offers no claim link: the TV shows only the code, to type into Studio.

The org picks one **theme** (eleven ids, default `gaff`) in Studio, applying to every space and every TV. The org and each space can have a **logo** as a pair of transparent PNG files, one for dark themes and one for light themes, at most 4096 px and 1 MiB, scaled to fit when shown (the server enforces the size and that the files are in the bucket; Studio checks the PNG and its pixel size). An org admin sets the org's; a space admin sets their space's. TVs read the theme, the org's logo and the logos of the spaces they play in from their manifest.

A screen or device deleted in Studio tells a connected TV so it can say it was removed; one that was offline simply finds its token no longer works.

### Spaces and roles

A **space** holds folders of media and playlists. A new server has one, `Main`. A screen is in one or more spaces and shows playlists from any of them; a playlist uses only its own space's media (copy or move a file to use it elsewhere). A screen in no space plays nothing until an org admin puts it in one. A space can be marked **Everyone**: every screen is in it, and everyone with a role anywhere has one there (up to editor).

| Role | Scope | Can |
|---|---|---|
| Org admin (`OIDC_ADMIN_GROUPS`, bootstrap token) | everything | spaces, screens, sign-in bindings, quotas, settings, plus all below |
| Org editor (`OIDC_EDITOR_GROUPS`) | every space | add and edit content and schedules anywhere; no people or settings |
| Space admin | their spaces | add and invite people, pair new screens into the space, plus all of editor |
| Space editor | their spaces | add and edit media, playlists and schedules |
| Space operator | their spaces | change what is playing (override, commands); no editing |

Space roles come from people added by hand and from email invitations; the highest wins. An invitation sends no mail: it becomes membership the first time someone signs in with that address and the provider says it is verified (`email_verified: true`), so the provider must send `email` and `email_verified`.

Upgrading a database from before spaces (schema version 21 or lower) replaces teams, libraries and content groups. It **drops all media, playlists, schedules, floor plan images, the organization picture and API keys**. Screens and devices stay paired, but play nothing until an org admin puts them in a space. Old files in the bucket are not deleted. A snapshot of the database is saved first (see below).

Upgrading to schema version 40 removes spaces' sign-in group bindings. Someone whose only access to a space came from a binding loses it, and their API keys stop working. Before upgrading, add those people to their spaces as members (Studio, Spaces, then the space's People).

### Mac display outputs

A Mac display output runs in a window (the default) or full screen (assignment setting `show_as`). Choosing full screen needs a current Studio, Node app and server: older ones drop the setting when they save assignments, which puts the output back in a window.

### Screen audio

A screen output plays audio unless it is turned off (assignment setting `audio`). One output per screen: a second one starts off, and mirrors don't take it. Update the Node app along with the server: an older one leaves the setting out when audio is off, which now means on.

### Screen groups and what plays

A **screen group** is a target like a screen: it can be scheduled, overridden, sent commands and given a background playlist. It belongs to one or more spaces, and its playlists come from them; a group can show a space's content on a screen that is not otherwise in that space. `All screens` and one group per space exist automatically. Org admins manage any group, a space admin those of their own spaces and screens.

What a screen plays, strongest first: manual override, one-off, weekly, background (the screen's own, else a group's). A screen holds one item per layer at a time, so saving a second is refused until you choose to replace the older one or skip those screens. Clashes that appear because a screen joined a group or space are flagged in notices instead.

### Quality profiles

The server never converts media; Studio applies a profile when it imports a file. The organization's profile
is the default one (`/v1/quality-profiles`); an organization admin picks it in Studio or the web console, and
a space may have its own.

| Profile | On import |
|---|---|
| Keep original (default) | Files upload as they are unless an Apple TV 4K can't play them |
| 1080p (save storage) | Video larger than 1920 px or over 12 Mbps becomes 1080p HEVC |
| 4K | Video larger than 3840 px or over 40 Mbps is converted to HEVC |
| Your own | Longest side, bitrate and codec you set |

Upgrading moves an organization to Keep original unless someone had chosen or edited the default. Spaces
keep a profile they picked. Stored files are never converted again.

**What uploads untouched** (every profile starts from this line; anything else is converted on the Mac or iPad):

| | Untouched | Converted |
|---|---|---|
| Video file | `.mov`, `.mp4`, `.m4v` | other containers (copied into `.mov` without re-encoding when the video itself is fine) |
| Video codec | H.264 (`avc1`) Baseline, Main or High, level 5.2 or lower; HEVC (`hvc1`, `dvh1`) Main or Main 10, level 5.1 or lower | ProRes, AV1, VP9, MPEG-4, `hev1`, `avc3`, 10-bit or 4:2:2 H.264, 4:2:2 HEVC |
| Picture | up to 4096 x 2160, either way up, up to 60 fps | larger or faster (scaled and, above 60 fps, halved) |
| Sound in video | AAC, Apple Lossless, MP3, PCM, AC-3, E-AC-3, FLAC | others (to Apple Lossless; the picture is not touched) |
| Audio | AAC, HE-AAC, Apple Lossless, MP3, FLAC, WAV, AIFF | others, including bare `.ac3` and `.caf` (to Apple Lossless) |
| Images | JPEG, PNG, HEIC/HEIF, GIF (first frame), TIFF | others (to HEIC, or PNG when transparent) |
| PDF | | always: players show images, so each page becomes a HEIC up to 3840 px on its long side |

Keep original converts video to HEVC Main 10 at 80 Mbps for 4K, 40 for 1080p and 20 below, keeping HDR.
The limits follow Apple's [Apple TV 4K](https://support.apple.com/en-us/111929) formats (up to 2160p60,
H.264/HEVC Main and Main 10) and the [HLS authoring specification](https://developer.apple.com/documentation/http-live-streaming/hls-authoring-specification-for-apple-devices)
levels. **Apple TV HD is not covered**: Apple limits it to 1080p, H.264 level 4.2 and HEVC SDR at 30 fps, so
give its spaces an H.264 profile with a 1920 px longest side and re-encoding turned on.

Originals are larger than converted files and count toward storage limits.

### Media storage

Files are in one S3 bucket (AWS or any S3-compatible store), set by the `STILLFRAME_S3_*` variables; nothing about storage is kept in the database, so the endpoint, bucket, credentials and prefix can be changed in configuration. Media bytes go directly between the apps and the bucket, not through the server. Without storage, uploads are refused (`storage_not_configured`).

Deleted playlists and files stay in Recently Deleted for 30 days, then are removed for good. Until then their files stay in the bucket and count toward storage limits.

Each upload gets a key of its own (`spaces/<space>/<random>/<name>`) that never changes: renaming and moving are database changes only, and copying a file or playlist shares the object, which is deleted when the last file using it goes. Each space can have a storage limit.

Players download from the bucket directly, so they need access to it. Studio uploads straight to the bucket, in parts for files over 64 MiB (up to S3's 5 TiB per file). Add a lifecycle rule that aborts incomplete multipart uploads after a few days; the server also aborts its own after 24 hours. The bucket's CORS settings don't matter (the apps aren't browsers). The access key needs `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on the prefix.

To move a server to another installation, copy the database and the bucket objects, then point the configuration at the new bucket.

## App updates

The server asks one public address for the newest release, at start and every six hours, and sends nothing about
itself. For a server with no internet access set `STILLFRAME_UPDATE_CHECK_URL=off`, or point it at your own copy:
`{"version":"1.2.3","build":45,"ios":"1.2.3","tvos":"1.2.3"}`. Only `version` (the Mac release) is required;
without `ios` and `tvos` no update is shown for iPhone, iPad or Apple TV.

An organization admin can then update Mac players from Studio or the web console, now or at a chosen time. A player
that doesn't come back after an update returns to the version it had. iPhone, iPad and Apple TV update from the App
Store.

A version stops being supported only when a newer feature can't work with it, never on a timeline. Such a device
is marked "must update" and keeps playing.

## API keys

Control surfaces such as the Bitfocus Companion module sign in with an API key instead of a person's token. A surface asks for a code (`POST /v1/auth/device_authorization`, the OAuth 2.0 device grant, RFC 8628), shows it, and a signed-in person approves it with `POST /v1/api-keys/claim`; the surface then collects the key once from `POST /v1/auth/token`. The key is minted at that moment, so no usable token is stored, and only its SHA-256 is kept.

- **What a key can do.** Operator or editor in chosen spaces, never more than the person who approved it. Admin keys, `monitor` keys (read `/v1/metrics` and nothing else, for Prometheus) and keys that never expire are made only with the direct, authenticated `POST /v1/api-keys`, never through a code: an unauthenticated requester chose the code and the label, so that path does not hand out the strongest credentials. A person may hold 25 unexpired keys. A key cannot make or manage keys or read the audit log, and adds screens only with the pairing scope below.
- **Pairing screens by script.** A key made with `"pairing": true` can also claim the code a new screen shows (`POST /v1/pairing/claim`), so an admin can set up many screens from a script, or let another system hand them out. It pairs only into the key's spaces (`space_ids` is required), never replaces a device, and unpairs only what it paired itself (`DELETE /v1/nodes/{id}?screens=delete`) while that stays in its spaces; for a device it paired that has several outputs, it can add a screen to one (`new_screen`). Only an admin of every space the key reaches can make one, the scope lapses with that admin's role, monitor keys can't have it, and each claim and unpairing is in the audit log under the key's name.

  ```sh
  curl -s -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
    -d '{"code":"H7K4PW","name":"Lobby TV","space_ids":["'$SPACE'"]}' https://signage.example/v1/pairing/claim
  ```

- **Approving safely.** `GET /v1/api-keys/claim/preview` shows what is asking (its label and User-Agent are unverified text; the requester's address is shown when the server knows it, see `STILLFRAME_TRUST_FORWARDED_FOR`). Confirm that the device is the one in front of you: a code relayed to you by someone else is the way this flow is attacked.
- **Operations.** Creating, renewing and revoking keys are limited to 60 per person per 15 minutes; the audit log is kept 400 days and at most 200,000 rows.
- **Guessing.** Each attempt uses one of 8 per person per 15 minutes, reserved before the lookup; a right code gives its attempt back, wrong ones stay counted. Unauthenticated codes (sign-in and pairing) are capped at 5,000 pending, and at 100 per address (IPv6: per /64) plus one for each device already paired from it; starts are budgeted at a burst of that number, then 10 per second.
- **Lifetime.** Keys expire after a year (`POST /v1/api-keys/{id}/renew`). Renewing needs the rights the key carries, so a person removed from a space cannot keep their key alive. Revoking (`DELETE /v1/api-keys/{id}`) closes the key's sockets. Roles are fixed when a key is made, so a key outlives its owner leaving a space until it expires or is revoked: review keys when people leave.
- **Format.** `sfk_` followed by 56 hex characters (the last 8 are a checksum), so secret scanners can match `sfk_[0-9a-f]{56}`. Org admins read the audit log at `GET /v1/audit-log` (kept 400 days).

## Limits

Every principal is budgeted so one client cannot exhaust the server: writes (a paired player 5 per second with a burst
of 20, people and keys 40 per second with a burst of 200) and new sockets answer `429 rate_limited` with
`retry_after_secs`; the heavy reads (media usage, schedule preview and timeline) share four slots and answer
`503 busy` when none frees up in three seconds. Request bodies are scanned before they are used: long strings are
`400 field_too_long`, long lists `400 too_many_items`, deep or huge JSON `400 too_complex`. Each kind of object has a
ceiling (for example 5,000 screens, 1,000 nodes, 200,000 media) and creating past it is `422 quota_exceeded`. A sweep
every ten minutes trims old screen events, resolved notices, long-expired keys and the audit log in bounded batches.

## Show dates

Playlist items can have `show_from` and `show_until` times in the organization's time zone.

- Players older than show dates ignore them and show every item. Update every player with the server.
- A Studio older than show dates makes a new item when it duplicates one, so the copy has no dates.

## Download and import

Organization admins can take a copy of everything from Studio or the web console: Organization Settings,
Download a Copy. It is a zip with your files in their stored formats, your data as JSON and a README, built
in your file storage under `.stillframe/exports/` and removed after 7 days. Only the database rows pass
through the data directory while it is built. A copy holds up to about 900 GB; past that, leave media files out. It is not a backup: it has no
keys, passwords or pairing secrets, and leaves out Recently Deleted.

If a CDN serves your bucket, don't let it serve `.stillframe/exports/`: the CDN's addresses are not signed.
The server only ever hands out signed links to a copy, straight from the bucket, each good for 15 minutes.
If storage refuses to delete a copy, the server keeps trying.

### Import a Copy

An organization admin can load the zip, as downloaded, into an **empty** organization on another server or a
hosted one: Organization Settings, Import a Copy (Studio or the web console; `POST /v1/imports` in the API).
The zip is uploaded into file storage in parts, so an interrupted upload carries on when the same file is
chosen again. The server then checks it, copies each file while verifying its SHA-256, and adds everything
in one step; if anything is wrong, nothing is added. A restart resumes it.

- Comes across: spaces, media and folders, playlists, soundtracks, templates, screens (names, spaces,
  groups, floor plan places), schedules, floor plans, quality profiles, time zone, theme, logos, brand,
  screen alerts and guest remote settings. Every id is new.
- Doesn't: people, invites and roles (a copy never gives anyone access; invite them), API keys, device
  pairings, the audit log and the organization's name.
- The copy must include media and fit in the organization's storage.
- Screens arrive with no device. On each, choose Connect a Device and enter the code its Apple TV shows.

The server reads the zip as untrusted: it refuses paths that lead elsewhere, links, encrypted or duplicate
entries and entries that unpack past their stated size, and checks every value in the data files.

### Load an unzipped copy from the command line

To load a copy into a new server, set it up with file storage, unzip the copy, and with the server stopped
run it once with the same settings (it refuses while a server is using the data folder):

```
stillframe-server import /path/to/the/unzipped/folder
```

It refuses a server that already has content. Spaces, media, playlists, soundtracks, schedules, screens,
floor plans, settings and the audit log come across with their ids. Screens and players pair again (what
each output did is listed in `data/players.json`), API keys are made again, and people get their spaces back
when they sign in with the same email address.

## Health, metrics and backups

- `GET /healthz` (no auth) answers 200 while the database is reachable; use it for container and proxy health checks.
- `GET /v1/metrics` (org admin or a `monitor` API key, which can read nothing else) is Prometheus text: screens, spaces, devices, sockets, API keys, pending codes, schema version, uptime and responses by method and status.
- Before applying a migration to an existing database the server saves a snapshot to `<data dir>/backups` (the last three are kept), and it refuses to start on a database written by a newer server. `db.sqlite` is owner-only.
- Continuous replication: on NixOS set `services.stillframe.backup.litestream.enable = true;` with `replicas` (Litestream replica definitions; put credentials in `environmentFile`, not in the config). Elsewhere run [Litestream](https://litestream.io) against `db.sqlite`. Media is not in the database: back up the bucket separately.

## NixOS

```nix
{
  inputs.stillframe.url = "github:TristonYoder/stillframe";
  # modules = [ stillframe.nixosModules.default ];
  services.stillframe = {
    enable = true;
    openFirewall = true;
    orgName = "Example Org";        # null = set in Studio's first-run setup
    orgTimezone = "America/Chicago"; # null = host zone (time.timeZone), editable in Studio
    bootstrapTokenFile = "/run/secrets/stillframe-token";
    oidc = {
      issuer = "https://id.example.com/application/o/screen/";
      clientId = "screen";
      adminGroups = [ "screen-admins" ];
    };
  };
}
```

The database lives in `/var/lib/stillframe`. Back up `db.sqlite` and the bucket together.

### Storage

Media needs S3 storage that both the server and every device can reach. Point at your own S3-compatible storage (AWS, Garage, Versity or another):

```nix
services.stillframe.storage = {
  endpoint = "https://s3.example.com";
  bucket = "stillframe";
  accessKeyId = "...";
  secretAccessKeyFile = "/run/secrets/stillframe-s3";
};
```

or let the module run a bundled [Versity S3 Gateway](https://github.com/versity/versitygw):

```nix
services.stillframe.localStorage = {
  enable = true;
  publicUrl = "https://media.example.org"; # your reverse proxy to 127.0.0.1:7470
};
```

On a LAN without a proxy, set `address = "0.0.0.0"`, `openFirewall = true` and `publicUrl = "http://<host>.local:7470"`.

The bundled storage is off by default and runs as its own service, user, port and data directory (`/var/lib/stillframe-storage`, ordinary files; back it up). It changes nothing about other storage services on the host. A secret is generated on first start unless `secretAccessKeyFile` is set.

## Docker

CI publishes a multi-arch image (amd64, arm64) to GHCR on every push to `main` (`latest`) and on `v*` tags (the version without the `v`).

```sh
docker run -d --name stillframe -p 8420:8420 \
  -e STILLFRAME_ORG_TIMEZONE=America/Chicago \
  -v stillframe-data:/data ghcr.io/tristonyoder/stillframe:latest
docker cp stillframe:/data/bootstrap-token .   # first-run admin token
```

- Media needs S3 storage: set `STILLFRAME_S3_ENDPOINT`, `STILLFRAME_S3_BUCKET`, `STILLFRAME_S3_ACCESS_KEY_ID` and `STILLFRAME_S3_SECRET_ACCESS_KEY_FILE`.
- Configuration is the same `STILLFRAME_*` environment as above. Set `STILLFRAME_ORG_TIMEZONE` (or set the timezone in Studio's first-run setup), since the container has no local timezone and defaults to UTC.
- The server runs as uid 1000. A named volume gets the right owner automatically. For a bind mount, `chown 1000:1000` the host directory first.
- The image has no shell, so read files with `docker cp`, not `docker exec`.
- For a token you provide, mount it and set `STILLFRAME_BOOTSTRAP_TOKEN_FILE`.
- Bonjour needs host networking (`--network host`) to reach the LAN. Otherwise set `STILLFRAME_BONJOUR=false` and enter the URL in the apps.

To build it yourself on a Linux builder: `nix build .#docker && docker load < result`.

## Troubleshooting

- **Clients cannot discover the server:** mDNS (UDP 5353) must be reachable; in Docker use host networking, or enter the URL manually. Check `STILLFRAME_BONJOUR` is not false. Advertisement failures only log a warning.
- **401 with an OIDC token:** `iss` must equal the configured issuer exactly (including trailing slash), `aud` must match the audience or client id, and `STILLFRAME_OIDC_TOKEN_TYPE` must match the token the client sends.
- **Signed in but no spaces visible:** an org admin must add the person to a space or invite their email address. Org admins and editors come from the IdP groups claim; check `STILLFRAME_OIDC_GROUPS_CLAIM`.
- **404 `organization_not_found`:** the client sent an `X-Organization` header for a different server; sign in again.
- **Lost bootstrap token:** read `<data dir>/bootstrap-token`, or set `STILLFRAME_BOOTSTRAP_TOKEN_FILE`.
- **Uploads fail with 422 `hash_mismatch`:** the object in the bucket differs from the declared SHA-256; re-upload.
- **Uploads fail with 422 `storage_unreachable`:** the server couldn't reach the bucket; the cause is in `params.detail`. Check the S3 endpoint, region, bucket, path-style setting and key permissions.
- **Uploads fail with 507 `insufficient_storage`:** the space's quota is full (`free_bytes` in the error).
- **Players don't download media:** they're redirected to S3 or the CDN URL; that host must be reachable from the TVs' network.
- **Scheduled content starts at the wrong hour:** schedule times are wall-clock in the organization's timezone. Check it in Studio's settings, then `STILLFRAME_ORG_TIMEZONE` / `services.stillframe.orgTimezone`. The server refuses to start with an unknown zone name.
- **Schedule doesn't switch while the server is down:** players switch offline only within the 48 h timeline they last fetched, and only to playlists they've finished caching. Let the screen reconnect once after editing the schedule.
- **Screen shows offline:** the device WebSocket (`/v1/ws`) must pass through any reverse proxy with upgrade headers enabled.
- **Reading an API error:** every error body has a stable `code`, often a `reason` and `params`, and an English `message`. The apps word the error themselves from `code` and `reason`; search the server log or `api/openapi.yaml` (the Error schema lists every code and reason) by those, not by the text Studio shows.
- **Verify a running server:** `DATA_DIR=./data scripts/smoke.sh` (needs `curl` and `jq`).

## License and contributing

AGPL-3.0, see [LICENSE](LICENSE). Contributions need a `git commit -s` sign-off under the terms in [CONTRIBUTING.md](CONTRIBUTING.md).

## Metrics

Prometheus text format, at `/v1/metrics` (org admin or a `monitor` API key).

`STILLFRAME_METRICS_LISTEN` adds a listener that serves the same at `/metrics` with no sign-in, for a
scraper on the same network: `127.0.0.1:9431`, a private or tailnet address, or `unix:/path.sock`.
Public and wildcard addresses are refused. Labels hold route templates, app and OS versions; never
ids or names.

## What a server reports

Nothing, unless you turn it on. With `STILLFRAME_TELEMETRY=true` (the Mac server app asks during
setup) the server sends once a day:

- a random install id, not made from your hardware
- the server version, operating system and processor type
- how many organizations, screens and spaces, as ranges (such as 2-5)
- which features are in use: schedule, soundtracks, screen groups, floor plans, guest remote, API
  keys, paired devices, sign-in, storage
- errors, as their kind, the place in the source code and the version

It never sends names, email addresses, addresses, file names, media or message text.

