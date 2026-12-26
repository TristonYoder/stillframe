-- A screen output with no audio setting now plays audio. Devices only re-read their jobs when the
-- version moves, and one that kept "off" would save it back.
UPDATE nodes SET assignments_version = assignments_version + 1
WHERE id IN (SELECT node_id FROM assignments WHERE job = 'program' AND json_type(settings, '$.audio') IS NULL);
