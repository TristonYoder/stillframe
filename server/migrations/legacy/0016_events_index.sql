-- The retention sweep walks each screen's events newest first to keep the last 500; let that walk use an index.
CREATE INDEX IF NOT EXISTS screen_events_screen_created ON screen_events(screen_id, created_at DESC);
