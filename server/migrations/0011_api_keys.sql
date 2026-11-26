-- API keys for unattended control surfaces (Bitfocus Companion and the like).
-- A key acts with a role on a snapshot of teams, capped by what its creator held. The token is stored hashed.
CREATE TABLE api_keys (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL,            -- viewer | editor | admin | monitor (admin = server admin, monitor = may read metrics; both minted only by a server admin)
  team_ids TEXT,                 -- JSON array of team ids; NULL = every team, now and later (server admins only)
  created_by TEXT NOT NULL,
  created_by_name TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT,               -- NULL = never (server admins only)
  last_used_at TEXT
);

-- Where a pairing code was requested from, so one address cannot hold every slot.
ALTER TABLE pairings ADD COLUMN requester_ip TEXT;

-- OAuth 2.0 Device Authorization Grant (RFC 8628): a control surface shows `user_code`, a signed-in person approves
-- it (recording a grant), and the surface collects the key once with `device_code`. The key is minted at that moment,
-- so no usable token is ever stored.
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
  grant_json TEXT,               -- set when approved: name, role, team_ids, expires_at, created_by, created_by_name
  approved_at TEXT,
  api_key_id TEXT,               -- set when the key was minted and handed over
  created_at TEXT NOT NULL
);
CREATE INDEX device_authorizations_user_code ON device_authorizations(user_code);
CREATE INDEX device_authorizations_ip ON device_authorizations(requester_ip);

-- Security-relevant events (key lifecycle for now). Server admins read it; nothing prunes it.
CREATE TABLE audit_log (
  id TEXT PRIMARY KEY,
  at TEXT NOT NULL,
  actor TEXT,
  actor_name TEXT,
  action TEXT NOT NULL,
  target TEXT,
  detail TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX audit_log_at ON audit_log(at);
