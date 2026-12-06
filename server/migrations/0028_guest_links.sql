-- Guest remote links: screen-scoped, expiring tokens for the Remote app.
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

-- Org default (settings table: guest_remote_enabled, guest_remote_duration_minutes) with per-space override.
ALTER TABLE spaces ADD COLUMN guest_remote_enabled INTEGER;
ALTER TABLE spaces ADD COLUMN guest_remote_duration_minutes INTEGER;
