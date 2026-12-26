-- Playlist items can hold show dates (inside `playlists.items`). No table changes: the new version
-- keeps an older server, which would save items without them, from opening this database.
SELECT 1;
