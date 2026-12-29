-- The organization's single picture is gone: it becomes the logo for dark backgrounds where there is none.
INSERT INTO settings (key, value) SELECT 'org_logo_light', value FROM settings WHERE key = 'org_image' AND value != ''
  ON CONFLICT (key) DO NOTHING;
-- One that wasn't taken keeps a row, so cleanup never deletes its file.
INSERT INTO settings (key, value) SELECT 'retired_org_image', value FROM settings WHERE key = 'org_image' AND value != ''
  AND value != (SELECT value FROM settings WHERE key = 'org_logo_light');
DELETE FROM settings WHERE key = 'org_image';
