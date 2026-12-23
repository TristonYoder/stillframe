ALTER TABLE nodes ADD COLUMN max_screens INTEGER NOT NULL DEFAULT 16;
UPDATE nodes
SET max_screens = MAX(
    16,
    (
        SELECT COUNT(*)
        FROM screens
        WHERE screens.node_id = nodes.id OR screens.created_by_node = nodes.id
    )
);
