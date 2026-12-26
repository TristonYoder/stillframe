-- NDI outputs a device should run: JSON list of {key, kind, ndi_name, ndi_groups, format}.
ALTER TABLE nodes ADD COLUMN wanted_outputs TEXT NOT NULL DEFAULT '[]';
