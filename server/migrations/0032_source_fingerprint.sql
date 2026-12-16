ALTER TABLE media ADD COLUMN source_fingerprint TEXT;
CREATE INDEX media_source_fingerprint ON media(source_fingerprint);
