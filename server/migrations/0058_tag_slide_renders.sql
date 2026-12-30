-- Marks the pictures the slide editor made before they had a mark. Also run after an import.

-- Linked from a slide: its overlays, and its flat picture. A slide not yet drawn still points at
-- the person's own picture, so the flat one must also carry the editor's name for it, which ends
-- in the start of its own SHA-256.
WITH items(item) AS (
  SELECT j.value FROM playlists p, json_each(p.items) j
  UNION ALL
  SELECT j.value FROM trash t, json_each(json_extract(t.data, '$.playlist.items')) j
  WHERE json_extract(t.data, '$.playlist.items') IS NOT NULL
),
overlays(id) AS (
  SELECT json_extract(item, '$.slide.overlay."2160"') FROM items
  UNION SELECT json_extract(item, '$.slide.overlay."1080"') FROM items
),
composites(id) AS (
  SELECT json_extract(item, '$.media_id') FROM items
  WHERE json_extract(item, '$.slide.source') IS NOT NULL
)
UPDATE media SET slide_render = 1
WHERE slide_render = 0 AND kind = 'image' AND (
  id IN (SELECT id FROM overlays WHERE id IS NOT NULL)
  OR (instr(name, ' ' || substr(sha256, 1, 8)) > 0
      AND id IN (SELECT id FROM composites WHERE id IS NOT NULL))
);

-- Left over from earlier edits: no slide links them any more. Only the editor's own output fits
-- all of this. They are hidden now and removed no sooner than 30 days from now.
UPDATE media SET slide_render = 1,
  render_unused_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+29 days')
WHERE slide_render = 0 AND kind = 'image' AND thumbnail_sha256 IS NULL
  AND ((width = 3840 AND height = 2160) OR (width = 1920 AND height = 1080))
  AND instr(name, ' ' || substr(sha256, 1, 8) || '.') > 0
  AND folder_id IN (SELECT id FROM media_folders
                    WHERE parent_id IS NULL AND name = 'Slides' COLLATE NOCASE)
  AND id NOT IN (SELECT media_id FROM playlist_uses)
  AND id NOT IN (SELECT media_id FROM playlist_source_media)
  AND id NOT IN (SELECT media_id FROM soundtrack_media)
  AND id NOT IN (SELECT media_id FROM template_media);

UPDATE media_folders SET slide_renders = 1
WHERE parent_id IS NULL AND name = 'Slides' COLLATE NOCASE
  AND id IN (SELECT folder_id FROM media WHERE slide_render = 1 AND folder_id IS NOT NULL);
