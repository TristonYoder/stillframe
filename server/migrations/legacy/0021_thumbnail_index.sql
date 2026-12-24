-- Blob requests look media up by thumbnail as well as by file.
CREATE INDEX IF NOT EXISTS media_thumbnail_sha256 ON media(thumbnail_sha256);
