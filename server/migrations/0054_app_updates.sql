-- What each player's app is, and the remote update asked of it.
CREATE TABLE node_apps (
  node_id TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
  platform TEXT,
  build INTEGER,
  can_update INTEGER NOT NULL DEFAULT 0,
  blocker TEXT
);

CREATE TABLE node_updates (
  node_id TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,
  version TEXT NOT NULL,
  build INTEGER,
  state TEXT NOT NULL,
  error TEXT,
  run_at TEXT,
  requested_by TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
