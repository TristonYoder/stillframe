-- Moving to another server: who to invite, which screen became which, and offers to players.
CREATE TABLE imported_people (
  email TEXT PRIMARY KEY,
  name TEXT,
  org_role TEXT,
  -- JSON [{"space_id", "role"}] with this server's ids.
  spaces TEXT NOT NULL
);

-- The id each screen had in the copy, for moving its player over.
CREATE TABLE imported_screens (
  source_id TEXT PRIMARY KEY,
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE
);

-- A player told to move. No key to the node, so the outcome outlives it.
CREATE TABLE node_moves (
  node_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  move_grant TEXT,
  state TEXT NOT NULL,
  error TEXT,
  expires_at TEXT,
  updated_at TEXT NOT NULL
);
