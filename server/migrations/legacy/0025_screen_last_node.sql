-- The device that last played a screen, so one switched to confidence or control can still be shown as that screen's.
ALTER TABLE screens ADD COLUMN last_node_id TEXT;
