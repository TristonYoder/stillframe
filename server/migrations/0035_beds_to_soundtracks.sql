CREATE TEMP TABLE _bed_map (
  playlist_id TEXT NOT NULL,
  bed_index INTEGER NOT NULL,
  start_id TEXT,
  end_id TEXT,
  start_idx INTEGER,
  end_idx INTEGER,
  item_count INTEGER NOT NULL,
  soundtrack_id TEXT NOT NULL,
  tracks_json TEXT NOT NULL,
  shuffle INTEGER NOT NULL,
  volume REAL NOT NULL,
  duck_volume REAL NOT NULL,
  fade_ms INTEGER NOT NULL,
  name TEXT NOT NULL,
  space_id TEXT NOT NULL,
  folder_id TEXT,
  updated_at TEXT NOT NULL,
  updated_by TEXT
);

WITH bed_rows AS (
  SELECT
    p.id AS playlist_id,
    CAST(b.key AS INTEGER) AS bed_index,
    json_extract(b.value, '$.start_item_id') AS start_id,
    json_extract(b.value, '$.end_item_id') AS end_id,
    json_array_length(p.items) AS item_count,
    CASE WHEN json_extract(b.value, '$.shuffle') THEN 1 ELSE 0 END AS shuffle,
    CAST(coalesce(json_extract(b.value, '$.volume'), 0.8) AS REAL) AS volume,
    CAST(coalesce(json_extract(b.value, '$.duck_volume'), 0.2) AS REAL) AS duck_volume,
    CAST(coalesce(json_extract(b.value, '$.fade_ms'), 1500) AS INTEGER) AS fade_ms,
    trim(coalesce(json_extract(b.value, '$.label'), '')) AS label,
    p.name AS playlist_name,
    p.space_id AS space_id,
    p.folder_id AS folder_id,
    p.updated_at AS updated_at,
    p.updated_by AS updated_by,
    p.items AS items_json,
    b.value AS bed_json,
    p.beds AS all_beds
  FROM playlists p, json_each(p.beds) b
  WHERE json_type(p.beds) = 'array'
),
filtered AS (
  SELECT br.*,
    coalesce((
      SELECT json_group_array(value) FROM (
        SELECT t.value AS value
        FROM json_each(
          CASE WHEN json_type(br.bed_json, '$.tracks') = 'array'
            THEN json_extract(br.bed_json, '$.tracks') ELSE '[]' END
        ) t
        WHERE t.value IS NOT NULL
          AND EXISTS (SELECT 1 FROM media m WHERE m.id = t.value)
        ORDER BY CAST(t.key AS INTEGER)
      )
    ), '[]') AS tracks_json
  FROM bed_rows br
)
INSERT INTO _bed_map
SELECT
  playlist_id,
  bed_index,
  start_id,
  end_id,
  (SELECT CAST(je.key AS INTEGER) FROM json_each(items_json) je
    WHERE json_extract(je.value, '$.id') = start_id LIMIT 1),
  (SELECT CAST(je.key AS INTEGER) FROM json_each(items_json) je
    WHERE json_extract(je.value, '$.id') = end_id LIMIT 1),
  item_count,
  lower(hex(randomblob(4)) || '-' || hex(randomblob(2)) || '-4'
    || substr(hex(randomblob(2)), 2, 3) || '-'
    || hex(randomblob(2)) || '-' || hex(randomblob(6))),
  tracks_json,
  shuffle,
  volume,
  duck_volume,
  fade_ms,
  CASE
    WHEN label <> '' THEN label
    ELSE playlist_name || ' music' || (
      SELECT CASE WHEN n <= 1 THEN '' ELSE ' ' || n END FROM (
        SELECT COUNT(*) AS n FROM json_each(all_beds) b2
        WHERE CAST(b2.key AS INTEGER) <= bed_index
          AND trim(coalesce(json_extract(b2.value, '$.label'), '')) = ''
      )
    )
  END,
  space_id,
  folder_id,
  updated_at,
  updated_by
FROM filtered
WHERE tracks_json <> '[]';

INSERT INTO soundtracks (
  id, space_id, folder_id, name, version, shuffle, volume, duck_volume, fade_ms,
  tracks, updated_at, updated_by
)
SELECT
  soundtrack_id, space_id, folder_id, name, 1, shuffle, volume, duck_volume, fade_ms,
  tracks_json, updated_at, updated_by
FROM _bed_map;

INSERT OR IGNORE INTO soundtrack_media (soundtrack_id, media_id)
SELECT bm.soundtrack_id, t.value
FROM _bed_map bm, json_each(bm.tracks_json) t
WHERE EXISTS (SELECT 1 FROM media m WHERE m.id = t.value);

UPDATE playlists
SET items = (
  SELECT json_group_array(json(new_value)) FROM (
    SELECT
      CASE
        WHEN start_map.soundtrack_id IS NOT NULL THEN
          json_set(
            je.value,
            '$.soundtrack',
            json_object('mode', 'set', 'soundtrack_id', start_map.soundtrack_id)
          )
        WHEN off_map.has_off = 1 THEN
          json_set(je.value, '$.soundtrack', json_object('mode', 'off'))
        ELSE je.value
      END AS new_value
    FROM json_each(playlists.items) je
    LEFT JOIN (
      SELECT playlist_id, start_idx, MIN(soundtrack_id) AS soundtrack_id
      FROM _bed_map
      WHERE start_idx IS NOT NULL
      GROUP BY playlist_id, start_idx
    ) start_map
      ON start_map.playlist_id = playlists.id
      AND start_map.start_idx = CAST(je.key AS INTEGER)
    LEFT JOIN (
      SELECT om.playlist_id, (om.end_idx + 1) AS off_idx, 1 AS has_off
      FROM _bed_map om
      WHERE om.end_idx IS NOT NULL
        AND (om.end_idx + 1) < om.item_count
        AND NOT EXISTS (
          SELECT 1 FROM _bed_map sm2
          WHERE sm2.playlist_id = om.playlist_id AND sm2.start_idx = (om.end_idx + 1)
        )
      GROUP BY om.playlist_id, (om.end_idx + 1)
    ) off_map
      ON off_map.playlist_id = playlists.id
      AND off_map.off_idx = CAST(je.key AS INTEGER)
    ORDER BY CAST(je.key AS INTEGER)
  )
)
WHERE id IN (SELECT playlist_id FROM _bed_map);

UPDATE playlists
SET soundtrack = (
  SELECT json_object('mode', 'set', 'soundtrack_id', bm.soundtrack_id)
  FROM _bed_map bm
  WHERE bm.playlist_id = playlists.id AND bm.start_idx = 0
  ORDER BY bm.bed_index
  LIMIT 1
)
WHERE id IN (SELECT playlist_id FROM _bed_map WHERE start_idx = 0);

INSERT OR IGNORE INTO playlist_soundtracks (playlist_id, soundtrack_id)
SELECT playlist_id, soundtrack_id FROM _bed_map;

DROP TABLE _bed_map;

ALTER TABLE playlists DROP COLUMN beds;
