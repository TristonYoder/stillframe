ALTER TABLE playlists ADD COLUMN soundtrack TEXT;
CREATE TABLE playlist_soundtracks (
    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    soundtrack_id TEXT NOT NULL REFERENCES soundtracks(id),
    PRIMARY KEY (playlist_id, soundtrack_id)
);
CREATE INDEX idx_playlist_soundtracks_soundtrack ON playlist_soundtracks(soundtrack_id);
