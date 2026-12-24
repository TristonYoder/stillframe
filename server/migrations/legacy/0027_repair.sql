-- Re-pairing a screen: what a revoked device token meant, the address a device last called from, and what a TV
-- tells Studio about itself before it is claimed.
CREATE TABLE revoked_tokens (
  token_hash TEXT PRIMARY KEY,
  reason TEXT NOT NULL,
  created_at TEXT NOT NULL
);
ALTER TABLE nodes ADD COLUMN last_ip TEXT;
ALTER TABLE pairings ADD COLUMN model TEXT;
ALTER TABLE pairings ADD COLUMN device_name TEXT;
ALTER TABLE pairings ADD COLUMN replaced INTEGER NOT NULL DEFAULT 0;
