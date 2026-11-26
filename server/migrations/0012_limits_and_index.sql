-- Migration 0011 is frozen. Later additions go here.

-- Screens a device made for itself (POST /v1/device/screens). Counted for life, not only while the device plays them,
-- so releasing and recreating screens cannot get round the per-device cap.
ALTER TABLE screens ADD COLUMN created_by_node TEXT;

-- The once-per-code audit check and filtered reads by action.
CREATE INDEX audit_log_action_target ON audit_log(action, target);
