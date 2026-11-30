# Stillframe

Digital signage server for Apple TV players. This README covers deployment and troubleshooting only.

Status: alpha. The server speaks plain HTTP; put it behind a TLS reverse proxy for anything beyond a trusted LAN. The Apple TV player and Studio editor apps live in a separate repository.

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
| `STILLFRAME_DATA_DIR` | ./data | `db.sqlite`, `backups/`, `tmp/` |
| `STILLFRAME_BOOTSTRAP_TOKEN_FILE` | | static server-admin bearer token |
| `STILLFRAME_OIDC_ISSUER` | | enables OIDC sign-in |
| `STILLFRAME_OIDC_CLIENT_ID` | | set this or the audience: with OIDC on, the server refuses to start without one |
| `STILLFRAME_OIDC_AUDIENCE` | client id | expected `aud`; tokens the issuer signed for other applications are refused |
| `STILLFRAME_OIDC_GROUPS_CLAIM` | groups | |
| `STILLFRAME_OIDC_ADMIN_GROUPS` | | comma list, grants server admin |
| `STILLFRAME_OIDC_TOKEN_TYPE` | access_token | or `id_token` |
| `STILLFRAME_BONJOUR` | true | mDNS advertisement |
| `STILLFRAME_ORG_NAME` | | organization name shown in the apps and on paired TVs; if unset, set it in Studio's first-run setup |
| `STILLFRAME_ORG_TIMEZONE` | host zone, else UTC | IANA zone for every schedule; if unset, Studio can set it. `STILLFRAME_TIMEZONE` is refused at startup |
| `STILLFRAME_LISTEN` | | `unix:/path/to.sock` listens on a unix socket instead of `BIND`:`PORT` (no Bonjour) |
| `STILLFRAME_PUBLIC_URL` | | externally reachable base URL when behind a reverse proxy; reported in `/v1/info` |
| `STILLFRAME_S3_ENDPOINT` | | default storage (any S3-compatible store); with any `S3_*` set, endpoint, bucket, key id and secret are all required |
| `STILLFRAME_S3_BUCKET` | | |
| `STILLFRAME_S3_ACCESS_KEY_ID` | | |
| `STILLFRAME_S3_SECRET_ACCESS_KEY_FILE` | | or `STILLFRAME_S3_SECRET_ACCESS_KEY` |
| `STILLFRAME_S3_REGION` | auto | |
| `STILLFRAME_S3_PREFIX` | | key prefix; each library lives under `<prefix>/libraries/<id>/` |
| `STILLFRAME_S3_PATH_STYLE` | true | |
| `STILLFRAME_TRUST_FORWARDED_FOR` | false | believe the last `X-Forwarded-For` hop as the client address: shown to whoever approves a sign-in code, and used for per-address limits on unauthenticated codes. Turn on only behind a proxy you control that sets it |
| `STILLFRAME_LISTEN_MODE` | 666 | octal permission bits of the unix socket; use 660 with a shared group to restrict who can connect |

The server is one organization. Its name and timezone come from the env vars above when set (then Studio shows them as locked), otherwise from first-run setup in Studio (`PATCH /v1/settings`, server admin). People belong to **Teams**; a team's `oidc_bindings` map sign-in groups (the IdP groups claim) to viewer, editor or admin. Server admins (`OIDC_ADMIN_GROUPS` or the bootstrap token) manage teams and settings. Screens, devices and floor plans belong to the organization; teams own content. Server admins put screens in content groups and give each team the content groups it reaches, and a team's playlists show on a screen only when they share a content group with it. A screen with no content group plays nothing until an admin adds one.

Upgrading to this release drops existing screens, devices and schedules: re-pair every device after the upgrade.

### Media libraries

Media lives in folders of **libraries**, which server admins manage in Studio. Every library is a place in an S3 bucket (AWS or any S3-compatible store); media bytes go directly between the apps and the bucket, not through the server.

- **Default storage:** set by the `STILLFRAME_S3_*` variables. The built-in library and every library added without its own settings use it. The database records only that they do, so the endpoint, bucket, credentials and prefix can be changed in configuration.
- **Own storage:** a library can have its own bucket, with an optional key prefix and CDN URL.

Without default storage the built-in library refuses uploads (`storage_not_configured`).

Players download from S3 or the CDN directly, so they need internet access to it. Studio uploads straight to the bucket, in parts for files over the part size (64 MiB by default, up to S3's 5 TiB per file). Add a lifecycle rule that aborts incomplete multipart uploads after a few days; the server also aborts its own after 24 hours. The bucket's CORS settings don't matter (the apps aren't browsers). The access key needs `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:AbortMultipartUpload` and `s3:ListBucket` on the prefix.

Between two libraries on the same endpoint, bucket and credentials, moving a file copies it inside the bucket; otherwise the server downloads and uploads it.

To move a server to another installation, copy the database and the bucket objects, then point the configuration at the new bucket. Libraries with their own storage keep the settings in the database.

Upgrading to this release removes libraries that were server directories, with their media, and empties the playlists that used them.

## API keys

Control surfaces such as the Bitfocus Companion module sign in with an API key instead of a person's token. A surface asks for a code (`POST /v1/auth/device_authorization`, the OAuth 2.0 device grant, RFC 8628), shows it, and a signed-in person approves it with `POST /v1/api-keys/claim`; the surface then collects the key once from `POST /v1/auth/token`. The key is minted at that moment, so no usable token is stored, and only its SHA-256 is kept.

- **What a key can do.** Viewer or editor on chosen teams, never more than the person who approved it. Server-admin keys, `monitor` keys (read `/v1/metrics` and nothing else, for Prometheus) and keys that never expire are made only with the direct, authenticated `POST /v1/api-keys`, never through a code: an unauthenticated requester chose the code and the label, so that path does not hand out the strongest credentials. A person may hold 25 unexpired keys. A key cannot make or manage keys, add screens, or read the audit log.
- **Approving safely.** `GET /v1/api-keys/claim/preview` shows what is asking (its label and User-Agent are unverified text; the requester's address is shown when the server knows it, see `STILLFRAME_TRUST_FORWARDED_FOR`). Confirm that the device is the one in front of you: a code relayed to you by someone else is the way this flow is attacked.
- **Operations.** Creating, renewing and revoking keys are limited to 60 per person per 15 minutes; the audit log is kept 400 days and at most 200,000 rows.
- **Guessing.** Each attempt uses one of 8 per person per 15 minutes, reserved before the lookup; a right code gives its attempt back, wrong ones stay counted. Unauthenticated codes are capped at 200 pending, 10 per address.
- **Lifetime.** Keys expire after a year (`POST /v1/api-keys/{id}/renew`). Renewing needs the rights the key carries, so a person removed from a team cannot keep their key alive. Revoking (`DELETE /v1/api-keys/{id}`) closes the key's sockets. Roles are fixed when a key is made, so a key outlives its owner leaving a team until it expires or is revoked: review keys when people leave.
- **Format.** `sfk_` followed by 56 hex characters (the last 8 are a checksum), so secret scanners can match `sfk_[0-9a-f]{56}`. Server admins read the audit log at `GET /v1/audit-log` (kept 400 days).

## Upgrading from a development build

Migrations are applied in order and recorded in `PRAGMA user_version`. `0011` and `0012` belong to this release and are now frozen. A database that already ran an earlier development draft of `0011` (before the API-key work was merged) can miss columns or tables, and must be recreated: this only concerns developer machines, not a database upgraded from a released version (the upgrade path from schema 7 and from 10 is tested).

## Limits

Every principal is budgeted so one client cannot exhaust the server: writes (a paired player 5 per second with a burst
of 20, people and keys 40 per second with a burst of 200) and new sockets answer `429 rate_limited` with
`retry_after_secs`; the heavy reads (library usage, schedule preview and timeline) share four slots and answer
`503 busy` when none frees up in three seconds. Request bodies are scanned before they are used: long strings are
`400 field_too_long`, long lists `400 too_many_items`, deep or huge JSON `400 too_complex`. Each kind of object has a
ceiling (for example 5,000 screens, 1,000 nodes, 200,000 media) and creating past it is `422 quota_exceeded`. A sweep
every ten minutes trims old screen events, resolved notices, long-expired keys and the audit log in bounded batches. Granting a media folder to
another team is open to anyone who can edit the folder, by design.

## Health, metrics and backups

- `GET /healthz` (no auth) answers 200 while the database is reachable; use it for container and proxy health checks.
- `GET /v1/metrics` (server admin or a `monitor` API key, which can read nothing else) is Prometheus text: screens, devices, sockets, API keys, pending codes, schema version, uptime and responses by method and status.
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
    orgName = "Grace Church";       # null = set in Studio's first-run setup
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

Media needs S3 storage that both the server and every device can reach. Point at your own (R2, Garage, Versity, AWS):

```nix
services.stillframe.storage = {
  endpoint = "https://<account>.r2.cloudflarestorage.com";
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
- **Signed in but no teams visible:** the IdP groups claim must contain a value listed in a team's `oidc_bindings`; check `STILLFRAME_OIDC_GROUPS_CLAIM`.
- **404 `organization_not_found`:** the client sent an `X-Organization` header for a different server; sign in again.
- **Lost bootstrap token:** read `<data dir>/bootstrap-token`, or set `STILLFRAME_BOOTSTRAP_TOKEN_FILE`.
- **Uploads fail with 422 `hash_mismatch`:** the object in the bucket differs from the declared SHA-256; re-upload.
- **Adding a library fails with `storage_unreachable`:** the server couldn't write, read back and delete a test file. Studio shows the cause (`params.detail` in the error): check the S3 endpoint, region, bucket, path-style setting and key permissions.
- **Uploads fail with 507 `insufficient_storage`:** the library's quota is full (`free_bytes` in the error).
- **Players don't download media:** they're redirected to S3 or the CDN URL; that host must be reachable from the TVs' network.
- **Scheduled content starts at the wrong hour:** schedule times are wall-clock in the organization's timezone. Check it in Studio's settings, then `STILLFRAME_ORG_TIMEZONE` / `services.stillframe.orgTimezone`. The server refuses to start with an unknown zone name.
- **Schedule doesn't switch while the server is down:** players switch offline only within the 48 h timeline they last fetched, and only to playlists they've finished caching. Let the screen reconnect once after editing the schedule.
- **Screen shows offline:** the device WebSocket (`/v1/ws`) must pass through any reverse proxy with upgrade headers enabled.
- **Reading an API error:** every error body has a stable `code`, often a `reason` and `params`, and an English `message`. The apps word the error themselves from `code` and `reason`; search the server log or `api/openapi.yaml` (the Error schema lists every code and reason) by those, not by the text Studio shows.
- **Verify a running server:** `DATA_DIR=./data scripts/smoke.sh` (needs `curl` and `jq`).

## License and contributing

AGPL-3.0, see [LICENSE](LICENSE). Contributions need a `git commit -s` sign-off under the terms in [CONTRIBUTING.md](CONTRIBUTING.md).
