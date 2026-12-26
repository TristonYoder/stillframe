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

-- When a frame last arrived from the screen's device; a disconnect doesn't move it.
ALTER TABLE screens ADD COLUMN last_heard_at TEXT;
