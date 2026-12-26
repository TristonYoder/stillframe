-- What each screen's device says about itself: at most one row an hour, a week of them.
CREATE TABLE screen_reports (
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  hour TEXT NOT NULL,
  reported_at TEXT NOT NULL,
  report TEXT NOT NULL,
  PRIMARY KEY (screen_id, hour)
);
