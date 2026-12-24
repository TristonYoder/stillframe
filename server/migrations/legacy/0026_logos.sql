-- A space's logo: a pair of transparent PNG bucket blobs, `light` for dark themes and `dark` for light themes.
-- The org's logo and theme live in `settings` (org_logo_light, org_logo_dark, org_theme).
ALTER TABLE spaces ADD COLUMN logo_light_sha256 TEXT;
ALTER TABLE spaces ADD COLUMN logo_dark_sha256 TEXT;
