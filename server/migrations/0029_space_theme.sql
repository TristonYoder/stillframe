-- A space's own theme for its screens; NULL uses the org's (settings.org_theme).
ALTER TABLE spaces ADD COLUMN theme TEXT;
