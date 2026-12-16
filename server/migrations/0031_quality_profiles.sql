-- Quality profiles for import. Spaces use the default when none is assigned.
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
CREATE UNIQUE INDEX quality_profiles_name_nocase
  ON quality_profiles(name COLLATE NOCASE);
CREATE UNIQUE INDEX quality_profiles_one_default
  ON quality_profiles(is_default) WHERE is_default = 1;

INSERT INTO quality_profiles(
  id, name, max_long_edge, video_bitrate_bps, codec,
  reencode_within_limits, is_default, created_at, updated_at
) VALUES (
  'standard-1080p', 'Standard (1080p)', 1920, 12000000, 'hevc',
  0, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
);
INSERT INTO quality_profiles(
  id, name, max_long_edge, video_bitrate_bps, codec,
  reencode_within_limits, is_default, created_at, updated_at
) VALUES (
  'high-4k', 'High (4K)', 3840, 40000000, 'hevc',
  0, 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
);

ALTER TABLE spaces ADD COLUMN quality_profile_id TEXT REFERENCES quality_profiles(id);
