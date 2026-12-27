-- DeckLink sound used to play on a Mac audio device, the system default when none was chosen. Now no
-- device means the sound goes into SDI, so outputs that already exist keep the default by name.
UPDATE nodes SET assignments_version = assignments_version + 1 WHERE id IN (
  SELECT node_id FROM assignments WHERE output_key LIKE 'decklink-%' AND job != 'off'
    AND json_type(settings, '$.audio') = 'object' AND json_extract(settings, '$.audio.device') IS NULL);
UPDATE assignments SET settings = json_set(settings, '$.audio.device', 'default',
    -- Only a program output played any sound.
    '$.audio.enabled', json(CASE WHEN job = 'program' AND json_extract(settings, '$.audio.enabled') THEN 'true' ELSE 'false' END))
  WHERE output_key LIKE 'decklink-%' AND job != 'off'
    AND json_type(settings, '$.audio') = 'object' AND json_extract(settings, '$.audio.device') IS NULL;
