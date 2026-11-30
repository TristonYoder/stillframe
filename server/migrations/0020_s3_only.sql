-- One kind of storage, S3. Local libraries go, with their folders and media. A library with no `s3` settings of its
-- own uses default storage. Playlists that used the removed media are emptied.
UPDATE playlists SET items = '[]', beds = '[]', version = version + 1 WHERE id IN (
  SELECT pm.playlist_id FROM playlist_media pm JOIN media m ON m.id = pm.media_id
  JOIN libraries l ON l.id = m.library_id WHERE l.kind = 'local');
DELETE FROM playlist_media WHERE playlist_id IN (
  SELECT pm.playlist_id FROM playlist_media pm JOIN media m ON m.id = pm.media_id
  JOIN libraries l ON l.id = m.library_id WHERE l.kind = 'local');
DELETE FROM notices WHERE media_id IN (
  SELECT m.id FROM media m JOIN libraries l ON l.id = m.library_id WHERE l.kind = 'local');
DELETE FROM media WHERE library_id IN (SELECT id FROM libraries WHERE kind = 'local');
DELETE FROM media_folders WHERE library_id IN (SELECT id FROM libraries WHERE kind = 'local');
DELETE FROM libraries WHERE kind = 'local';
ALTER TABLE libraries DROP COLUMN kind;
ALTER TABLE libraries DROP COLUMN path;
