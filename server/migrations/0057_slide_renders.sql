-- A slide's pictures are the server's own files: kept and served like any other, never listed.
ALTER TABLE media ADD COLUMN slide_render INTEGER NOT NULL DEFAULT 0;
-- When a render was first found with nothing using it.
ALTER TABLE media ADD COLUMN render_unused_at TEXT;
-- A folder made to hold renders; hidden while it holds nothing else.
ALTER TABLE media_folders ADD COLUMN slide_renders INTEGER NOT NULL DEFAULT 0;
