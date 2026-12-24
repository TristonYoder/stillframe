-- How a screen is drawn on its floor plan: a picture of what it plays at a chosen width, or a small icon.
ALTER TABLE screens ADD COLUMN placement_width REAL;
ALTER TABLE screens ADD COLUMN placement_style TEXT;
