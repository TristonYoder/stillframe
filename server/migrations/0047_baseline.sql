-- Schema version 47, for an empty database. Older databases get there through legacy/.
-- Timestamps are RFC 3339 UTC text; `*_json` and list columns are JSON text.

-- Settings and people

CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE users (
  subject TEXT PRIMARY KEY,
  display_name TEXT,
  email TEXT,
  last_seen_at TEXT NOT NULL,
  timezone TEXT,
  -- Sign-in groups of the latest request; NULL means not seen yet.
  idp_groups TEXT,
  -- Unix seconds of those groups; an older token can't overwrite them.
  idp_groups_at INTEGER
);

-- Spaces

CREATE TABLE quality_profiles (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  max_long_edge INTEGER,
  video_bitrate_bps INTEGER NOT NULL,
  codec TEXT NOT NULL,
  reencode_within_limits INTEGER NOT NULL DEFAULT 0,
  is_default INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX quality_profiles_name_nocase ON quality_profiles(name COLLATE NOCASE);
CREATE UNIQUE INDEX quality_profiles_one_default ON quality_profiles(is_default) WHERE is_default = 1;

CREATE TABLE spaces (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  -- All screens are in it, and everyone with a role anywhere has one here.
  everyone INTEGER NOT NULL DEFAULT 0,
  quota_bytes INTEGER,
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  logo_light_sha256 TEXT,
  logo_dark_sha256 TEXT,
  guest_remote_enabled INTEGER,
  guest_remote_duration_minutes INTEGER,
  theme TEXT,
  -- NULL uses the default profile.
  quality_profile_id TEXT REFERENCES quality_profiles(id)
);

CREATE TABLE space_members (
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  subject TEXT NOT NULL,
  role TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (space_id, subject)
);
CREATE INDEX space_members_subject ON space_members(subject);

CREATE TABLE space_invites (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  -- Lower case.
  email TEXT NOT NULL,
  role TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (space_id, email)
);
CREATE INDEX space_invites_email ON space_invites(email);

-- Content

CREATE TABLE media_folders (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  parent_id TEXT REFERENCES media_folders(id),
  name TEXT NOT NULL,
  created_at TEXT NOT NULL,
  position INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX media_folders_parent ON media_folders(parent_id);
CREATE UNIQUE INDEX media_folders_name ON media_folders(space_id, COALESCE(parent_id, ''), name COLLATE NOCASE);

CREATE TABLE media (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  -- NULL once the file is missing; `path` keeps where it was.
  folder_id TEXT REFERENCES media_folders(id),
  name TEXT NOT NULL,
  path TEXT NOT NULL,
  -- Bucket key: never changed by rename or move, new per upload, shared only by copies.
  object_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  mime TEXT NOT NULL,
  width INTEGER,
  height INTEGER,
  duration_ms INTEGER,
  codec TEXT,
  hdr INTEGER,
  frame_rate REAL,
  source_filename TEXT,
  source_sha256 TEXT,
  thumbnail_sha256 TEXT,
  size INTEGER NOT NULL,
  missing_at TEXT,
  created_by TEXT,
  created_at TEXT NOT NULL,
  source_fingerprint TEXT,
  -- 0: the bucket never checked `sha256`, so hash lookups rank it last.
  sha_verified INTEGER NOT NULL DEFAULT 1,
  -- A file in Recently Deleted is also marked missing, so players and lists leave it out.
  trash_id TEXT,
  trash_folder_id TEXT
);
CREATE INDEX media_trash ON media(trash_id) WHERE trash_id IS NOT NULL;
CREATE INDEX media_sha ON media(sha256);
CREATE INDEX media_thumbnail_sha256 ON media(thumbnail_sha256);
CREATE INDEX media_source_sha256 ON media(source_sha256);
CREATE INDEX media_source_fingerprint ON media(source_fingerprint);
CREATE INDEX media_space ON media(space_id);
CREATE INDEX media_object_key ON media(object_key);
CREATE UNIQUE INDEX media_name ON media(folder_id, name COLLATE NOCASE) WHERE folder_id IS NOT NULL;

CREATE TABLE playlists (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  folder_id TEXT REFERENCES media_folders(id) ON DELETE SET NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  loop INTEGER NOT NULL,
  defaults TEXT NOT NULL,
  items TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT,
  soundtrack TEXT,
  sections TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX playlists_space ON playlists(space_id);

CREATE TABLE playlist_media (
  playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (playlist_id, media_id)
);
CREATE INDEX playlist_media_media ON playlist_media(media_id);

CREATE TABLE soundtracks (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  folder_id TEXT REFERENCES media_folders(id) ON DELETE SET NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  shuffle INTEGER NOT NULL DEFAULT 0,
  volume REAL NOT NULL,
  duck_volume REAL NOT NULL,
  fade_ms INTEGER NOT NULL,
  tracks TEXT NOT NULL DEFAULT '[]',
  updated_at TEXT NOT NULL,
  updated_by TEXT
);
CREATE INDEX soundtracks_space ON soundtracks(space_id);

CREATE TABLE soundtrack_media (
  soundtrack_id TEXT NOT NULL REFERENCES soundtracks(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (soundtrack_id, media_id)
);
CREATE INDEX soundtrack_media_media ON soundtrack_media(media_id);

CREATE TABLE playlist_soundtracks (
  playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  soundtrack_id TEXT NOT NULL REFERENCES soundtracks(id),
  PRIMARY KEY (playlist_id, soundtrack_id)
);
CREATE INDEX idx_playlist_soundtracks_soundtrack ON playlist_soundtracks(soundtrack_id);

-- Uploads and bucket objects

-- Multipart uploads in progress.
CREATE TABLE media_uploads (
  id TEXT PRIMARY KEY,
  s3_upload_id TEXT NOT NULL,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  folder_id TEXT NOT NULL,
  name TEXT NOT NULL,
  replaces TEXT,
  object_key TEXT NOT NULL UNIQUE,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  part_size INTEGER NOT NULL,
  part_count INTEGER NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE media_upload_parts (
  upload_id TEXT NOT NULL REFERENCES media_uploads(id) ON DELETE CASCADE,
  number INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  PRIMARY KEY (upload_id, number)
);

-- Objects signed (or joined) but not registered as media yet.
CREATE TABLE media_upload_targets (
  object_key TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  folder_id TEXT NOT NULL,
  name TEXT NOT NULL,
  replaces TEXT,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  sha_verified INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX media_upload_targets_created_at ON media_upload_targets(created_at);

-- Thumbnails, floor plan images and organization pictures: one object per content hash.
CREATE TABLE bucket_blobs (
  sha256 TEXT PRIMARY KEY,
  space_id TEXT REFERENCES spaces(id) ON DELETE SET NULL,
  size INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  created_by TEXT,
  -- 1 until the object is seen in the bucket.
  pending INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX bucket_blobs_created_at ON bucket_blobs(created_at);
CREATE INDEX bucket_blobs_pending ON bucket_blobs(pending) WHERE pending = 1;

-- Deleted object keys, remembered until `expires_at`.
CREATE TABLE object_tombstones (
  object_key TEXT PRIMARY KEY,
  expires_at TEXT NOT NULL
);
CREATE INDEX object_tombstones_expires_at ON object_tombstones(expires_at);

-- Devices and screens

CREATE TABLE floor_plans (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  image_sha256 TEXT,
  image_width INTEGER,
  image_height INTEGER,
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE nodes (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  model TEXT,
  os_version TEXT,
  app_version TEXT,
  outputs TEXT NOT NULL DEFAULT '[]',
  single INTEGER NOT NULL DEFAULT 0,
  mode TEXT NOT NULL DEFAULT 'player',
  assignments_version INTEGER NOT NULL DEFAULT 0,
  applied_assignments_version INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  last_seen_at TEXT,
  created_by TEXT,
  capabilities TEXT,
  last_ip TEXT,
  max_screens INTEGER NOT NULL DEFAULT 16
);

-- The spaces of screens a device creates for itself later.
CREATE TABLE node_spaces (
  node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  PRIMARY KEY (node_id, space_id)
);

CREATE TABLE screens (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  -- The background playlist.
  fallback_playlist_id TEXT REFERENCES playlists(id) ON DELETE SET NULL,
  timezone TEXT,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  -- 1 while a manual override is on; a NULL playlist with it is still an override.
  override_set INTEGER NOT NULL DEFAULT 0,
  override_playlist_id TEXT,
  override_until TEXT,
  override_set_at TEXT,
  override_set_by TEXT,
  override_set_by_name TEXT,
  override_space_id TEXT,
  placement_plan_id TEXT REFERENCES floor_plans(id) ON DELETE SET NULL,
  placement_x REAL,
  placement_y REAL,
  node_id TEXT REFERENCES nodes(id),
  created_by_node TEXT,
  override_group_id TEXT,
  placement_width REAL,
  placement_style TEXT,
  -- The device it was on before being detached.
  last_node_id TEXT,
  -- When a frame last arrived from the screen's device; a disconnect doesn't move it.
  last_heard_at TEXT
);
CREATE INDEX screens_node ON screens(node_id);

CREATE TABLE screen_spaces (
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  PRIMARY KEY (screen_id, space_id)
);
CREATE INDEX screen_spaces_space ON screen_spaces(space_id);

CREATE TABLE assignments (
  node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  output_key TEXT NOT NULL,
  job TEXT NOT NULL,
  screen_id TEXT REFERENCES screens(id) ON DELETE SET NULL,
  settings TEXT NOT NULL DEFAULT '{}',
  updated_by TEXT,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (node_id, output_key)
);
CREATE INDEX assignments_screen ON assignments(screen_id);

CREATE TABLE screen_groups (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  fallback_playlist_id TEXT REFERENCES playlists(id) ON DELETE SET NULL,
  -- Members this group's background leaves alone, because something else is their background.
  fallback_skip_screen_ids TEXT NOT NULL DEFAULT '[]',
  fallback_set_at TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE screen_group_spaces (
  group_id TEXT NOT NULL REFERENCES screen_groups(id) ON DELETE CASCADE,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  PRIMARY KEY (group_id, space_id)
);

CREATE TABLE screen_group_screens (
  group_id TEXT NOT NULL REFERENCES screen_groups(id) ON DELETE CASCADE,
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  PRIMARY KEY (group_id, screen_id)
);
CREATE INDEX screen_group_screens_screen ON screen_group_screens(screen_id);

-- Schedules

CREATE TABLE schedule_entries (
  id TEXT PRIMARY KEY,
  playlist_id TEXT REFERENCES playlists(id) ON DELETE CASCADE,
  title TEXT,
  screen_ids TEXT NOT NULL DEFAULT '[]',
  kind TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  days TEXT NOT NULL DEFAULT '[]',
  start_time TEXT,
  end_time TEXT,
  starts_on TEXT,
  ends_on TEXT,
  skip_dates TEXT NOT NULL DEFAULT '[]',
  starts_at TEXT,
  ends_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  group_ids TEXT NOT NULL DEFAULT '[]',
  skip_screen_ids TEXT NOT NULL DEFAULT '[]',
  created_by TEXT,
  -- 1 while it clashes with another entry.
  needs_resolution INTEGER NOT NULL DEFAULT 0
);

-- Tokens, keys and guest links

CREATE TABLE pairings (
  id TEXT PRIMARY KEY,
  code TEXT NOT NULL,
  secret_hash TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  screen_id TEXT,
  device_token TEXT,
  token_delivered INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'single',
  mode TEXT NOT NULL DEFAULT 'player',
  node_id TEXT,
  requester_ip TEXT,
  model TEXT,
  device_name TEXT,
  replaced INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX pairings_code ON pairings(code);

CREATE TABLE revoked_tokens (
  token_hash TEXT PRIMARY KEY,
  reason TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE api_keys (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL,
  -- NULL means every space, including later ones.
  space_ids TEXT,
  created_by TEXT NOT NULL,
  created_by_name TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT,
  last_used_at TEXT
);
CREATE INDEX api_keys_created_by ON api_keys(created_by);

-- OAuth device grant (RFC 8628); the key is minted when collected, so no token is stored.
CREATE TABLE device_authorizations (
  id TEXT PRIMARY KEY,
  device_code_hash TEXT NOT NULL UNIQUE,
  user_code TEXT NOT NULL,       -- normalized: upper case, no dash
  client_name TEXT,              -- what the requester called itself (unverified, shown to the approver)
  user_agent TEXT,
  requester_ip TEXT,             -- the requester's address, when known (see trust_forwarded_for)
  expires_at TEXT NOT NULL,
  interval_secs INTEGER NOT NULL,
  last_polled_at TEXT,
  grant_json TEXT,               -- set when approved
  approved_at TEXT,
  api_key_id TEXT,               -- set when the key was minted and handed over
  created_at TEXT NOT NULL
);
CREATE INDEX device_authorizations_user_code ON device_authorizations(user_code);
CREATE INDEX device_authorizations_ip ON device_authorizations(requester_ip);

CREATE TABLE guest_links (
  id TEXT PRIMARY KEY,
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  token_hash TEXT NOT NULL UNIQUE,
  created_by TEXT NOT NULL,
  created_by_name TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked_at TEXT,
  last_used_at TEXT
);
CREATE INDEX guest_links_screen ON guest_links(screen_id);
CREATE INDEX guest_links_hash ON guest_links(token_hash);

-- History and notices

CREATE TABLE screen_events (
  id TEXT PRIMARY KEY,
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  user_sub TEXT,
  user_name TEXT,
  space_id TEXT,
  detail TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);
CREATE INDEX screen_events_screen ON screen_events(screen_id, created_at);
CREATE INDEX screen_events_screen_created ON screen_events(screen_id, created_at DESC);

CREATE TABLE notices (
  id TEXT PRIMARY KEY,
  user_sub TEXT,
  kind TEXT NOT NULL,
  screen_id TEXT,
  entry_id TEXT,
  detail TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  resolved_at TEXT,
  dismissed_at TEXT,
  media_id TEXT
);
CREATE INDEX notices_user ON notices(user_sub);

CREATE TABLE audit_log (
  id TEXT PRIMARY KEY,
  at TEXT NOT NULL,
  actor TEXT,
  actor_name TEXT,
  action TEXT NOT NULL,
  target TEXT,
  detail TEXT NOT NULL DEFAULT '{}',
  -- 1: written by an org admin or the system; pruned after other rows.
  org_level INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX audit_log_at ON audit_log(at);
CREATE INDEX audit_log_action_target ON audit_log(action, target);

-- Screen offline alerts: one row per outage, mutes, and mail waiting for the hosting gateway.
CREATE TABLE screen_outages (
  id TEXT PRIMARY KEY,
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  started_at TEXT NOT NULL,
  -- NULL while the outage is open.
  ended_at TEXT,
  -- Back online, waiting to see that it stays.
  back_since TEXT,
  -- Since when it should have been playing; NULL while nothing is scheduled.
  due_from TEXT,
  alerted_at TEXT,
  -- JSON list of the names emailed.
  emailed_to TEXT NOT NULL DEFAULT '[]'
);
CREATE UNIQUE INDEX screen_outages_open ON screen_outages(screen_id) WHERE ended_at IS NULL;
CREATE INDEX screen_outages_ended ON screen_outages(ended_at);

CREATE TABLE alert_mutes (
  screen_id TEXT PRIMARY KEY REFERENCES screens(id) ON DELETE CASCADE,
  until TEXT NOT NULL
);

CREATE TABLE alert_outbox (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  payload TEXT NOT NULL,
  created_at TEXT NOT NULL
);

-- Recently Deleted: one row per thing a person deleted, kept until restored or purged.
CREATE TABLE trash (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  -- playlist, file or folder
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  deleted_at TEXT NOT NULL,
  deleted_by TEXT,
  deleted_by_name TEXT,
  data TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX trash_space ON trash(space_id);
CREATE INDEX trash_deleted_at ON trash(deleted_at);

-- Downloads of the whole organization: one row per request, removed when the file is.
CREATE TABLE exports (
  id TEXT PRIMARY KEY,
  requested_by TEXT NOT NULL,
  requested_by_name TEXT,
  created_at TEXT NOT NULL,
  include_media INTEGER NOT NULL,
  include_audit_log INTEGER NOT NULL,
  status TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  finished_at TEXT,
  expires_at TEXT,
  object_key TEXT,
  upload_id TEXT,
  -- Which bucket the file went to; a storage move leaves it behind.
  storage TEXT,
  size INTEGER NOT NULL DEFAULT 0,
  bytes_done INTEGER NOT NULL DEFAULT 0,
  bytes_total INTEGER NOT NULL DEFAULT 0,
  files INTEGER NOT NULL DEFAULT 0,
  missing_files INTEGER NOT NULL DEFAULT 0,
  error TEXT
);

-- Files of removed or abandoned copies that storage has not let go of yet.
CREATE TABLE export_leftovers (
  object_key TEXT PRIMARY KEY,
  upload_id TEXT,
  storage TEXT NOT NULL,
  tries INTEGER NOT NULL DEFAULT 0,
  retry_at TEXT NOT NULL
);

-- What each screen's device says about itself: at most one row an hour, a week of them.
CREATE TABLE screen_reports (
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  hour TEXT NOT NULL,
  reported_at TEXT NOT NULL,
  report TEXT NOT NULL,
  PRIMARY KEY (screen_id, hour)
);

CREATE TABLE templates (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  source TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT
);
CREATE INDEX templates_space ON templates(space_id);

CREATE TABLE template_media (
  template_id TEXT NOT NULL REFERENCES templates(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (template_id, media_id)
);
CREATE INDEX template_media_media ON template_media(media_id);

-- Files only a slide's design names: kept, but not part of what players fetch or the playlist's size.
CREATE TABLE playlist_source_media (
  playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (playlist_id, media_id)
);
CREATE INDEX playlist_source_media_media ON playlist_source_media(media_id);

-- Every file a playlist holds on to. The two tables never share a row.
CREATE VIEW playlist_uses AS
  SELECT playlist_id, media_id FROM playlist_media
  UNION ALL SELECT playlist_id, media_id FROM playlist_source_media;

-- Seed rows

INSERT INTO spaces (id, name, position, created_at)
  VALUES ('main', 'Main', 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));

INSERT INTO quality_profiles (
  id, name, max_long_edge, video_bitrate_bps, codec,
  reencode_within_limits, is_default, created_at, updated_at
) VALUES (
  'standard-1080p', 'Standard (1080p)', 1920, 12000000, 'hevc',
  0, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
), (
  'high-4k', 'High (4K)', 3840, 40000000, 'hevc',
  0, 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
);
