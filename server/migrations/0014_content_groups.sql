-- "Tags" are now "content groups". Same data, new names; nothing is copied or lost.
ALTER TABLE tags RENAME TO content_groups;
ALTER TABLE team_tags RENAME TO team_content_groups;
ALTER TABLE screen_tags RENAME TO screen_content_groups;
ALTER TABLE playlist_tags RENAME TO playlist_content_groups;

ALTER TABLE team_content_groups RENAME COLUMN tag_id TO content_group_id;
ALTER TABLE screen_content_groups RENAME COLUMN tag_id TO content_group_id;
ALTER TABLE playlist_content_groups RENAME COLUMN tag_id TO content_group_id;
ALTER TABLE schedule_entries RENAME COLUMN tag_ids TO content_group_ids;

DROP INDEX team_tags_tag;
DROP INDEX playlist_tags_tag;
DROP INDEX screen_tags_tag;
CREATE INDEX team_content_groups_group ON team_content_groups(content_group_id);
CREATE INDEX playlist_content_groups_group ON playlist_content_groups(content_group_id);
CREATE INDEX screen_content_groups_group ON screen_content_groups(content_group_id);

-- teams.screen_access stored the word 'tags' (the default too); SQLite cannot change a default in place, so the
-- column is rebuilt.
ALTER TABLE teams ADD COLUMN screen_access_new TEXT NOT NULL DEFAULT 'content_groups';
UPDATE teams SET screen_access_new = CASE screen_access WHEN 'tags' THEN 'content_groups' ELSE screen_access END;
ALTER TABLE teams DROP COLUMN screen_access;
ALTER TABLE teams RENAME COLUMN screen_access_new TO screen_access;

-- Stored words and JSON keys.
UPDATE notices SET kind = 'ungrouped_screen' WHERE kind = 'untagged_screen';
UPDATE screen_events SET kind = 'content_groups', detail = replace(detail, '"tag_ids"', '"content_group_ids"') WHERE kind = 'tags';
