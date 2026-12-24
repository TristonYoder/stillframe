-- Playlists belong to teams; libraries list the teams that may use their media.

-- home_team_id only picks the playlist's folder tree; access comes from playlist_teams.
ALTER TABLE playlists RENAME COLUMN team_id TO home_team_id;

CREATE TABLE playlist_teams (
  playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  PRIMARY KEY (playlist_id, team_id)
);
CREATE INDEX playlist_teams_team ON playlist_teams(team_id);
INSERT INTO playlist_teams (playlist_id, team_id) SELECT id, home_team_id FROM playlists;

CREATE TABLE library_teams (
  library_id TEXT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
  team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  PRIMARY KEY (library_id, team_id)
);
-- Carry folder grants and folder tags over to library access.
INSERT OR IGNORE INTO library_teams (library_id, team_id)
  SELECT f.library_id, g.team_id FROM media_folder_grants g JOIN media_folders f ON f.id = g.folder_id;
INSERT OR IGNORE INTO library_teams (library_id, team_id)
  SELECT f.library_id, tt.team_id FROM media_folder_tags ft JOIN media_folders f ON f.id = ft.folder_id
  JOIN team_tags tt ON tt.tag_id = ft.tag_id;
INSERT OR IGNORE INTO library_teams (library_id, team_id)
  SELECT DISTINCT f.library_id, t.id FROM media_folder_tags ft JOIN media_folders f ON f.id = ft.folder_id
  JOIN teams t ON t.screen_access = 'all';

DROP TABLE media_folder_grants;
DROP TABLE media_folder_tags;
