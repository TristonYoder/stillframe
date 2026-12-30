ALTER TABLE quality_profiles ADD COLUMN keep_original INTEGER NOT NULL DEFAULT 0;
-- A profile someone already gave the built-in's name keeps working under another.
UPDATE quality_profiles SET name = name || ' (custom)' WHERE name = 'Keep original' COLLATE NOCASE;
INSERT INTO quality_profiles (
  id, name, max_long_edge, video_bitrate_bps, codec,
  reencode_within_limits, is_default, keep_original, created_at, updated_at
) VALUES (
  'keep-original', 'Keep original', NULL, 80000000, 'hevc',
  0, 0, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
);
-- The seeded default, never touched, means nobody picked a profile: it gives way. Any other
-- default, or an edited one, stays. Stored files are not touched.
UPDATE quality_profiles SET is_default = 0
  WHERE id = 'standard-1080p' AND name = 'Standard (1080p)' AND max_long_edge = 1920
    AND video_bitrate_bps = 12000000 AND codec = 'hevc' AND reencode_within_limits = 0
    AND updated_at = created_at;
UPDATE quality_profiles SET is_default = 1
  WHERE id = 'keep-original' AND NOT EXISTS (SELECT 1 FROM quality_profiles WHERE is_default = 1);
UPDATE OR IGNORE quality_profiles SET name = '1080p (save storage)'
  WHERE id = 'standard-1080p' AND name = 'Standard (1080p)';
UPDATE OR IGNORE quality_profiles SET name = '4K' WHERE id = 'high-4k' AND name = 'High (4K)';
