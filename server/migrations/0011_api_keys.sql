-- API keys for unattended control surfaces (Bitfocus Companion and the like).
-- A key acts with a role on a snapshot of teams, capped by what its creator held. The token is stored hashed.
CREATE TABLE api_keys (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL,            -- viewer | editor | admin (admin = server admin, minted only by a server admin)
  team_ids TEXT,                 -- JSON array of team ids; NULL = every team, now and later (server admins only)
  created_by TEXT NOT NULL,
  created_by_name TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT,
  last_used_at TEXT
);

-- A control pairing is claimed with POST /v1/api-keys/claim and hands the key to the surface once.
ALTER TABLE pairings ADD COLUMN api_key_id TEXT;
ALTER TABLE pairings ADD COLUMN api_key_token TEXT;
